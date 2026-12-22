//! The geometry of a Deep Zoom pyramid, from the native levels alone: level sizes, the native
//! level each Deep Zoom level reads, and the native region of each tile.

use crate::core::error::{CorruptKind, InvalidRequest, Result, corrupt};

use super::options::{DeepZoomOptions, LevelSelection};

/// One native level the pyramid is built from: its size and its downsample from level 0.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NativeLevel {
    pub width: u64,
    pub height: u64,
    pub downsample: f64,
}

/// What a Deep Zoom tile is made of: the region of a native level to read, in that level's
/// pixels, and the size it is resized to.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileRegion {
    /// Native level read.
    pub level: usize,
    /// Left edge of the region.
    pub x: i64,
    /// Top edge of the region.
    pub y: i64,
    /// Width of the region.
    pub width: u32,
    /// Height of the region.
    pub height: u32,
    /// Width of the tile, overlap included.
    pub tile_width: u32,
    /// Height of the tile, overlap included.
    pub tile_height: u32,
}

/// The slide's non-empty rectangle in level-0 pixels: the `openslide.bounds-*` properties, each
/// missing one defaulting to the full image (`deepzoom.py`'s defaults).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Bounds {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

/// The geometry of a pyramid, from the native levels alone (no slide: unit-testable).
#[derive(Clone, Debug)]
pub(crate) struct Pyramid {
    tile_size: u64,
    overlap: u64,
    pub(crate) dimensions: Vec<(u64, u64)>,
    pub(crate) tiles: Vec<(u64, u64)>,
    /// Per Deep Zoom level.
    links: Vec<Link>,
    /// Per native level.
    areas: Vec<Area>,
    native_levels: usize,
}

/// The native level a Deep Zoom level reads from.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Link {
    level: usize,
    /// Native pixels per Deep Zoom pixel.
    downsample: f64,
}

/// The part of a native level the pyramid covers, in its coordinates: from `origin` (the bounds'
/// corner, fractional) to `end` (exclusive; the level's size without bounds).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    origin: (f64, f64),
    end: (i64, i64),
}

impl Pyramid {
    pub(crate) fn new(
        levels: &[NativeLevel],
        bounds: Option<Bounds>,
        options: &DeepZoomOptions,
    ) -> Result<Pyramid> {
        if options.tile_size == 0 {
            return Err(
                InvalidRequest::Settings("Deep Zoom tile size must be at least 1".into()).into(),
            );
        }
        // an overlap reaching past the neighbour tile: no viewer can place that tile
        if options.overlap > options.tile_size {
            return Err(InvalidRequest::Settings(
                format!(
                    "Deep Zoom overlap {} larger than the tile size {}",
                    options.overlap, options.tile_size
                )
                .into(),
            )
            .into());
        }
        if let LevelSelection::FinerWithin(t) = options.level_selection
            && (!t.is_finite() || t < 0.0)
        {
            return Err(InvalidRequest::Settings(
                format!("Deep Zoom level tolerance must be finite and non-negative, not {t}")
                    .into(),
            )
            .into());
        }
        let l0 = levels
            .first()
            .ok_or_else(|| corrupt(CorruptKind::Inconsistent, "no level"))?;
        // per native level: the covered size, and where it starts and ends
        let (sizes, areas): (Vec<(u64, u64)>, Vec<Area>) = levels
            .iter()
            .map(|l| match bounds {
                None => (
                    (l.width, l.height),
                    Area {
                        origin: (0.0, 0.0),
                        end: (clamp_i64(l.width), clamp_i64(l.height)),
                    },
                ),
                Some(b) => {
                    // deepzoom.py's ceil(size * bounds / l0 size), multiplied first: exact up
                    // to 2^53, so level 0 covers exactly the bounds' width and height
                    let w = (l.width as f64 * b.width / l0.width as f64).ceil() as u64;
                    let h = (l.height as f64 * b.height / l0.height as f64).ceil() as u64;
                    let origin = (b.x / l.downsample, b.y / l.downsample);
                    let end = |o: f64, size: u64, full: u64| {
                        clamp_i64(full).min((o + size as f64).ceil() as i64)
                    };
                    (
                        (w, h),
                        Area {
                            origin,
                            end: (end(origin.0, w, l.width), end(origin.1, h, l.height)),
                        },
                    )
                }
            })
            .unzip();

        let mut size = sizes[0];
        let mut dimensions = vec![size];
        while size.0 > 1 || size.1 > 1 {
            size = (size.0.div_ceil(2).max(1), size.1.div_ceil(2).max(1));
            dimensions.push(size);
        }
        dimensions.reverse();
        let tile_size = u64::from(options.tile_size);
        let tiles = dimensions
            .iter()
            .map(|&(w, h)| (w.div_ceil(tile_size), h.div_ceil(tile_size)))
            .collect();
        let count = dimensions.len();
        let links = (0..count)
            .map(|z| {
                let l0_z_downsample = 2f64.powi((count - z - 1) as i32);
                let level = select(levels, l0_z_downsample, options.level_selection);
                Link {
                    level,
                    downsample: l0_z_downsample / levels[level].downsample,
                }
            })
            .collect();
        Ok(Pyramid {
            tile_size,
            overlap: u64::from(options.overlap),
            dimensions,
            tiles,
            links,
            areas,
            native_levels: levels.len(),
        })
    }

    /// Checks that level `level` has tile (`col`, `row`).
    fn check(&self, level: usize, col: u64, row: u64) -> Result<()> {
        let Some(&(cols, rows)) = self.tiles.get(level) else {
            return Err(InvalidRequest::DeepZoomLevel {
                level,
                levels: self.tiles.len(),
            }
            .into());
        };
        if col >= cols || row >= rows {
            return Err(InvalidRequest::DeepZoomTile {
                level,
                col,
                row,
                cols,
                rows,
            }
            .into());
        }
        Ok(())
    }

    /// The part of level `level` tile (`col`, `row`) covers, overlap included, in that level's
    /// pixels: `(x, y, width, height)`.
    pub(crate) fn tile_rect(
        &self,
        level: usize,
        col: u64,
        row: u64,
    ) -> Result<(u64, u64, u64, u64)> {
        self.check(level, col, row)?;
        let (width, height) = self.dimensions[level];
        let (t, o) = (self.tile_size, self.overlap);
        // one axis: the start and length, in Deep Zoom pixels. The tile and the overlap on both
        // its sides, cut at the edges of the level: the last tile may be narrower than the overlap
        let axis = |i: u64, size: u64| {
            let start = (t * i).saturating_sub(o);
            let end = (t * i).saturating_add(t).saturating_add(o).min(size);
            (start, end - start)
        };
        let (x, w) = axis(col, width);
        let (y, h) = axis(row, height);
        Ok((x, y, w, h))
    }

    pub(crate) fn tile_region(&self, level: usize, col: u64, row: u64) -> Result<TileRegion> {
        let (x, y, w, h) = self.tile_rect(level, col, row)?;
        Ok(self.rect_region(level, x, y, w, h))
    }

    /// The native region a rectangle of Deep Zoom level `level` (in its pixels, inside it) is
    /// read from, and its size.
    pub(crate) fn rect_region(&self, level: usize, x: u64, y: u64, w: u64, h: u64) -> TileRegion {
        let link = self.links[level];
        let area = self.areas[link.level];
        let (rx, rw) = map_axis(link.downsample, area.origin.0, area.end.0, x, w);
        let (ry, rh) = map_axis(link.downsample, area.origin.1, area.end.1, y, h);
        TileRegion {
            level: link.level,
            x: rx,
            y: ry,
            width: rw,
            height: rh,
            tile_width: clamp_u32(clamp_i64(w)),
            tile_height: clamp_u32(clamp_i64(h)),
        }
    }

    /// [`Pyramid::rect_region`], `None` for a level the pyramid does not have.
    pub(crate) fn rect_region_checked(
        &self,
        level: usize,
        x: u64,
        y: u64,
        w: u64,
        h: u64,
    ) -> Option<TileRegion> {
        let link = self.links.get(level)?;
        self.areas.get(link.level)?;
        Some(self.rect_region(level, x, y, w, h))
    }

    /// Whether level `level` is made from the next finer level (four pixels of it for each of its
    /// own) rather than read from a native level: when it would read more than
    /// [`COMPOSE_ABOVE`] native pixels per pixel of the coarsest native level, or more than
    /// [`COMPOSE_GAP`] of another (native levels more than 16 times apart). Its reads, and
    /// those of the levels it is made from, then stay within a few times its tile size however
    /// large the slide.
    pub(crate) fn composed(&self, level: usize) -> bool {
        let Some(link) = self.links.get(level) else {
            return false;
        };
        let coarsest = link.level + 1 == self.native_levels;
        level + 1 < self.links.len()
            && (link.downsample > COMPOSE_GAP || (coarsest && link.downsample > COMPOSE_ABOVE))
    }
}

/// Native pixels per Deep Zoom pixel past which a level reading the coarsest native level is
/// made from the next finer level ([`Pyramid::composed`]): the levels above the coarsest native
/// one but the first, whose reads would grow with the slide.
const COMPOSE_ABOVE: f64 = 3.0;

/// The same for the other native levels: past every spacing of real pyramids (16 times at
/// most, 8 native pixels per Deep Zoom pixel), so that only a crafted or unusual gap is.
const COMPOSE_GAP: f64 = 8.0;

/// The native level a Deep Zoom level of downsample `downsample` reads from.
fn select(levels: &[NativeLevel], downsample: f64, selection: LevelSelection) -> usize {
    match selection {
        LevelSelection::Finer => best_level(levels, downsample),
        LevelSelection::FinerWithin(t) => best_level(levels, downsample * (1.0 + t)),
        LevelSelection::Closest => {
            let distance = |l: &NativeLevel| (l.downsample - downsample).abs();
            let mut best = 0;
            for (i, l) in levels.iter().enumerate().skip(1) {
                if distance(l) < distance(&levels[best]) {
                    best = i;
                }
            }
            best
        }
    }
}

/// OpenSlide's best level: the one before the first coarser than `downsample`, else the last.
fn best_level(levels: &[NativeLevel], downsample: f64) -> usize {
    if downsample < levels[0].downsample {
        return 0;
    }
    levels
        .iter()
        .skip(1)
        .position(|l| downsample < l.downsample)
        .unwrap_or(levels.len() - 1)
}

/// The native start and length of one axis of a Deep Zoom rectangle.
///
/// A coarser native level can round its size down past the rectangle's start: start on its
/// last pixel and stretch it, rather than stretching the background a read would paint there.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the float arithmetic of the Deep Zoom region, clamped before it is a length"
)]
pub(crate) fn map_axis(
    downsample: f64,
    origin: f64,
    end: i64,
    z_start: u64,
    z_size: u64,
) -> (i64, u32) {
    let start = ((origin + downsample * z_start as f64).floor() as i64).min(end - 1);
    let len = (end - start)
        .min((downsample * z_size as f64).ceil() as i64)
        .max(1);
    (start, clamp_u32(len))
}

fn clamp_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn clamp_u32(v: i64) -> u32 {
    u32::try_from(v.max(0)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::core::error::Error;

    /// Native levels, each `(downsample, width, height)`.
    fn levels(list: &[(f64, u64, u64)]) -> Vec<NativeLevel> {
        list.iter()
            .map(|&(downsample, width, height)| NativeLevel {
                width,
                height,
                downsample,
            })
            .collect()
    }

    /// Native levels with the given downsamples over a 100000 x 80000 level 0, sizes rounded
    /// down as files store them.
    fn by_downsample(downsamples: &[f64]) -> Vec<NativeLevel> {
        let list: Vec<_> = downsamples
            .iter()
            .map(|&d| (d, (100_000.0 / d) as u64, (80_000.0 / d) as u64))
            .collect();
        levels(&list)
    }

    fn pyramid(levels: &[NativeLevel], options: DeepZoomOptions) -> Pyramid {
        Pyramid::new(levels, None, &options).unwrap()
    }

    /// Native level picked for each Deep Zoom level, coarsest first, of the `n` finest levels.
    fn picked(downsamples: &[f64], n: usize, selection: LevelSelection) -> Vec<usize> {
        let p = pyramid(
            &by_downsample(downsamples),
            DeepZoomOptions::default().with_level_selection(selection),
        );
        p.links[p.links.len() - n..]
            .iter()
            .map(|l| l.level)
            .collect()
    }

    /// deepzoom.py's level sizes: halved and rounded up down to 1 x 1, coarsest first.
    fn deepzoom_py_dimensions(w: u64, h: u64) -> Vec<(u64, u64)> {
        let (mut w, mut h) = (w as f64, h as f64);
        let mut out = vec![(w as u64, h as u64)];
        while w > 1.0 || h > 1.0 {
            w = (w / 2.0).ceil().max(1.0);
            h = (h / 2.0).ceil().max(1.0);
            out.push((w as u64, h as u64));
        }
        out.reverse();
        out
    }

    #[test]
    fn dimensions_and_tiles_follow_deepzoom_py() {
        for (w, h) in [(300, 250), (1, 1), (1, 7), (93442, 52162), (65536, 65537)] {
            let p = pyramid(&levels(&[(1.0, w, h)]), DeepZoomOptions::default());
            assert_eq!(p.dimensions, deepzoom_py_dimensions(w, h), "{w}x{h}");
            for (&(w, h), &(c, r)) in p.dimensions.iter().zip(&p.tiles) {
                assert_eq!(
                    (c, r),
                    (
                        (w as f64 / 254.0).ceil() as u64,
                        (h as f64 / 254.0).ceil() as u64
                    )
                );
            }
        }
        let p = pyramid(&levels(&[(1.0, 300, 250)]), DeepZoomOptions::default());
        assert_eq!(p.dimensions.len(), 10);
        assert_eq!(p.dimensions[0], (1, 1));
        assert_eq!(p.tiles[9], (2, 1));
    }

    #[test]
    fn level_selection_on_gt450_svs() {
        // Deep Zoom levels 16x, 8x, 4x, 2x, 1x
        let gt450 = [1.0, 4.0001, 16.0005];
        assert_eq!(picked(&gt450, 5, LevelSelection::Finer), [1, 1, 0, 0, 0]);
        assert_eq!(
            picked(&gt450, 5, LevelSelection::FinerWithin(0.0)),
            [1, 1, 0, 0, 0]
        );
        assert_eq!(
            picked(&gt450, 5, LevelSelection::FinerWithin(0.01)),
            [2, 1, 1, 0, 0]
        );
        assert_eq!(picked(&gt450, 5, LevelSelection::Closest), [2, 1, 1, 0, 0]);
        // and 4.00012: within 1 % too
        assert_eq!(
            picked(&[1.0, 4.00012, 16.0005], 3, LevelSelection::default()),
            [1, 0, 0]
        );
    }

    #[test]
    fn level_selection_on_leica_scn() {
        // Deep Zoom levels 32x, 16x, 8x, 4x, 2x, 1x: slightly finer native levels, every
        // strategy reads them
        let scn = [1.0, 3.9999, 15.999];
        for s in [
            LevelSelection::Finer,
            LevelSelection::FinerWithin(0.01),
            LevelSelection::Closest,
        ] {
            assert_eq!(picked(&scn, 6, s), [2, 2, 1, 1, 0, 0], "{s:?}");
        }
    }

    #[test]
    fn closest_may_upscale_where_finer_within_does_not() {
        // Deep Zoom levels 2x, 1x: 2.9 is closer to 2 than 1 is, and 45 % coarser
        let odd = [1.0, 2.9];
        assert_eq!(picked(&odd, 2, LevelSelection::Closest), [1, 0]);
        assert_eq!(picked(&odd, 2, LevelSelection::FinerWithin(0.01)), [0, 0]);
        // a tie goes to the finer level: 3 is as far from 2 as 1 is
        assert_eq!(picked(&[1.0, 3.0], 2, LevelSelection::Closest), [0, 0]);
    }

    #[test]
    fn default_selection_allows_one_percent() {
        let lv = by_downsample(&[1.0, 4.0001, 16.0005, 64.002]);
        for d in [
            0.5, 1.0, 2.0, 3.97, 3.98, 4.0, 8.0, 15.85, 15.9, 16.0, 63.4, 64.0, 1e6,
        ] {
            let within = lv
                .iter()
                .rposition(|l| l.downsample <= d * 1.01)
                .unwrap_or(0);
            assert_eq!(select(&lv, d, LevelSelection::default()), within, "{d}");
        }
    }

    /// Tile sizes and overlaps refused, with their message (tolerances: [`tolerances`]); an
    /// overlap equal to the tile size is accepted.
    #[rstest]
    #[case::no_tile_size(0, 0, Some("Deep Zoom tile size must be at least 1"))]
    #[case::overlap_one_over(2, 3, Some("Deep Zoom overlap 3 larger than the tile size 2"))]
    #[case::largest_overlap(
        254,
        u32::MAX,
        Some("Deep Zoom overlap 4294967295 larger than the tile size 254")
    )]
    #[case::overlap_equal(2, 2, None)]
    #[case::largest_both(u32::MAX, u32::MAX, None)]
    fn tile_sizes_and_overlaps(#[case] tile: u32, #[case] overlap: u32, #[case] err: Option<&str>) {
        let options = DeepZoomOptions::default()
            .with_tile_size(tile)
            .with_overlap(overlap);
        match (
            Pyramid::new(&levels(&[(1.0, 100, 100)]), None, &options),
            err,
        ) {
            (Err(Error::InvalidRequest(InvalidRequest::Settings(m))), Some(want)) => {
                assert_eq!(m.as_ref(), want);
            }
            (Ok(_), None) => {}
            (got, want) => panic!("{:?} for {want:?}", got.map(|p| p.dimensions.len())),
        }
    }

    #[test]
    fn overlap_and_edge_tiles() {
        // 1000 x 600 at level 0 only: the last Deep Zoom level reads 1:1
        let p = pyramid(
            &levels(&[(1.0, 1000, 600)]),
            DeepZoomOptions::default().with_overlap(1),
        );
        let top = p.dimensions.len() - 1;
        assert_eq!(p.tiles[top], (4, 3));
        let r = |c, row| p.tile_region(top, c, row).unwrap();
        // first tile: overlap on the right and bottom only
        assert_eq!(
            r(0, 0),
            TileRegion {
                level: 0,
                x: 0,
                y: 0,
                width: 255,
                height: 255,
                tile_width: 255,
                tile_height: 255
            }
        );
        // inner tile: both sides
        assert_eq!(
            (r(1, 1).x, r(1, 1).width, r(1, 1).tile_width),
            (253, 256, 256)
        );
        // last column: 1000 - 3 * 254 = 238 px, plus the left overlap
        assert_eq!(
            (r(3, 0).x, r(3, 0).width, r(3, 0).tile_width),
            (761, 239, 239)
        );
        // last row: 600 - 2 * 254 = 92 px
        assert_eq!(
            (r(0, 2).y, r(0, 2).height, r(0, 2).tile_height),
            (507, 93, 93)
        );
        // the level below reads twice its size, clamped at the level's end
        let r = p.tile_region(top - 1, 1, 1).unwrap();
        assert_eq!((r.x, r.width, r.tile_width), (506, 494, 247));
        assert_eq!((r.y, r.height, r.tile_height), (506, 94, 47));
        assert!(matches!(
            p.tile_region(top, 4, 0),
            Err(Error::InvalidRequest(InvalidRequest::DeepZoomTile {
                cols: 4,
                rows: 3,
                ..
            }))
        ));
        assert!(matches!(
            p.tile_region(top + 1, 0, 0),
            Err(Error::InvalidRequest(InvalidRequest::DeepZoomLevel { .. }))
        ));
    }

    #[test]
    fn non_integer_downsamples_read_in_level_coordinates() {
        // a GT450-like level 1 of downsample 4.0001: the 4x Deep Zoom level reads it 1:1.0000x
        let lv = levels(&[(1.0, 93442, 52162), (4.0001, 23360, 13040)]);
        let p = pyramid(&lv, DeepZoomOptions::default());
        let z = p.dimensions.len() - 3; // 4x
        assert_eq!(p.links[z].level, 1);
        assert_eq!(p.dimensions[z], (23361, 13041));
        // tile starts are the exact start rounded down: contiguous, never a gap
        let (cols, _) = p.tiles[z];
        let mut next = 0;
        for c in 0..cols {
            let r = p.tile_region(z, c, 0).unwrap();
            assert!(
                r.x <= next && r.x + i64::from(r.width) >= next,
                "tile {c}: {r:?}"
            );
            next = r.x + i64::from(r.width);
        }
        // the Deep Zoom level is a pixel wider than the native one: the last column's read
        // ends on the level's last pixel
        let last = p.tile_region(z, cols - 1, 0).unwrap();
        assert_eq!(last.x + i64::from(last.width), 23360);
    }

    #[test]
    fn edge_tile_past_a_coarser_level_starts_on_its_last_pixel() {
        // level 1 is 1 % coarser and rounded down: 99 px (201 / 2.02) where the 2x Deep Zoom
        // level has 101, whose last pixel starts at 100 / 1.01 = 99.0099
        let lv = levels(&[(1.0, 201, 201), (2.02, 99, 99)]);
        let p = pyramid(&lv, DeepZoomOptions::default().with_tile_size(1));
        let z = p.dimensions.len() - 2;
        assert_eq!((p.links[z].level, p.dimensions[z]), (1, (101, 101)));
        let r = p.tile_region(z, 100, 100).unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (98, 98, 1, 1));
        assert_eq!((r.tile_width, r.tile_height), (1, 1));
    }

    #[test]
    fn limit_bounds_follow_deepzoom_py() {
        // SCN-like: level 1 of downsample 3.9999 (sizes rounded), bounds inside level 0
        let lv = levels(&[(1.0, 40000, 30000), (3.9999, 10000, 7500)]);
        let b = Bounds {
            x: 1001.0,
            y: 2003.0,
            width: 20001.0,
            height: 10007.0,
        };
        let p = Pyramid::new(&lv, Some(b), &DeepZoomOptions::default()).unwrap();
        // level 0 of the pyramid is the bounds, exactly
        assert_eq!(*p.dimensions.last().unwrap(), (20001, 10007));
        // level 1's part: ceil(10000 * 20001 / 40000), ceil(7500 * 10007 / 30000)
        let a = p.areas[1];
        assert_eq!(a.origin, (1001.0 / 3.9999, 2003.0 / 3.9999));
        assert_eq!(
            a.end,
            (
                (1001.0 / 3.9999 + 5001.0f64).ceil() as i64,
                (2003.0 / 3.9999 + 2502.0f64).ceil() as i64
            )
        );
        // the first tile of the full-resolution level starts at the bounds' corner
        let top = p.dimensions.len() - 1;
        let r = p.tile_region(top, 0, 0).unwrap();
        assert_eq!((r.level, r.x, r.y), (0, 1001, 2003));
        // the last one ends on the bounds' last pixel
        let (cols, rows) = p.tiles[top];
        let r = p.tile_region(top, cols - 1, rows - 1).unwrap();
        assert_eq!(r.x + i64::from(r.width), 1001 + 20001);
        assert_eq!(r.y + i64::from(r.height), 2003 + 10007);
        // the 4x level reads level 1 from its fractional origin, rounded down
        let z = top - 2;
        assert_eq!(p.links[z].level, 1);
        let r = p.tile_region(z, 1, 0).unwrap();
        assert_eq!(
            r.x,
            (1001.0f64 / 3.9999 + 4.0 / 3.9999 * 254.0).floor() as i64
        );
        // without bounds properties the bounds are the whole slide: the same pyramid
        let whole = Bounds {
            x: 0.0,
            y: 0.0,
            width: 40000.0,
            height: 30000.0,
        };
        let a = Pyramid::new(&lv, Some(whole), &DeepZoomOptions::default()).unwrap();
        let b = pyramid(&lv, DeepZoomOptions::default());
        assert_eq!(a.dimensions, b.dimensions);
        assert_eq!(a.areas, b.areas);
    }

    /// Per Deep Zoom level, coarsest first: whether it is made from the next finer level.
    fn composed(p: &Pyramid) -> Vec<bool> {
        (0..p.links.len()).map(|z| p.composed(z)).collect()
    }

    #[test]
    fn composed_levels_are_above_the_coarsest_native_one_but_the_first() {
        // GT450: native 1, 4.0001, 16.0005; Deep Zoom 16x reads 16.0005, 32x reads it 2:1,
        // 64x and coarser are composed
        let p = pyramid(
            &by_downsample(&[1.0, 4.0001, 16.0005]),
            DeepZoomOptions::default(),
        );
        let n = p.links.len();
        let c = composed(&p);
        assert_eq!(&c[n - 6..], [false; 6], "32x to 1x are read");
        assert!(
            c[..n - 6].iter().all(|&c| c),
            "64x and coarser are composed"
        );
        // a single level: 2x is read, 4x and coarser composed
        let p = pyramid(&levels(&[(1.0, 1000, 600)]), DeepZoomOptions::default());
        let n = p.links.len();
        assert_eq!(&composed(&p)[n - 2..], [false, false]);
        assert!(composed(&p)[..n - 2].iter().all(|&c| c));
        // levels 4 and 16 times apart are never composed between native levels
        for list in [&[1.0, 4.0, 16.0, 64.0][..], &[1.0, 16.0, 256.0]] {
            let p = pyramid(&by_downsample(list), DeepZoomOptions::default());
            let last = list.len() - 1;
            for (z, l) in p.links.iter().enumerate() {
                if l.level != last {
                    assert!(!p.composed(z), "{list:?} level {z}");
                }
            }
        }
    }

    /// Whatever the slide's size or level spacing and the tile size, a level is composed or
    /// reads at most 8 native pixels per pixel: a block's region stays bounded (no read of a
    /// whole level), and composition ends at the full-resolution level.
    #[test]
    fn reads_are_bounded_on_hostile_geometries() {
        let side = 1u64 << 31; // the largest level side a slide may have
        let huge = [
            levels(&[(1.0, side, side)]),
            levels(&[(1.0, side, 1)]),
            // a crafted gap: 2^31 x 2^31 then 1 x 1
            levels(&[(1.0, side, side), (side as f64, 1, 1)]),
            levels(&[(1.0, side, side), (1024.0, side / 1024, side / 1024)]),
        ];
        let block = 256u64;
        for lv in &huge {
            for selection in [
                LevelSelection::Finer,
                LevelSelection::FinerWithin(0.01),
                LevelSelection::Closest,
            ] {
                for tile in [1, 254, 4096] {
                    let options = DeepZoomOptions::default()
                        .with_tile_size(tile)
                        .with_level_selection(selection);
                    let p = pyramid(lv, options);
                    let n = p.links.len();
                    assert!(!p.composed(n - 1));
                    for z in 0..n {
                        if p.composed(z) {
                            continue;
                        }
                        assert!(p.links[z].downsample <= 8.0, "{z}: {:?}", p.links[z]);
                        let (w, h) = p.dimensions[z];
                        let (bw, bh) = (w.min(block), h.min(block));
                        let r = p.rect_region(z, w - bw, h - bh, bw, bh);
                        let max = 8 * block as u32 + 1;
                        assert!(r.width <= max && r.height <= max, "{z}: {r:?}");
                    }
                }
            }
        }
    }

    /// Level sizes halved and rounded up down to 1 x 1, for tiny and odd slides.
    #[rstest]
    #[case::one_pixel(1, 1, vec![(1, 1)])]
    #[case::two_by_one(2, 1, vec![(1, 1), (2, 1)])]
    #[case::one_by_five(1, 5, vec![(1, 1), (1, 2), (1, 3), (1, 5)])]
    #[case::five_by_three(5, 3, vec![(1, 1), (2, 1), (3, 2), (5, 3)])]
    #[case::power_of_two(8, 8, vec![(1, 1), (2, 2), (4, 4), (8, 8)])]
    #[case::one_past(9, 1, vec![(1, 1), (2, 1), (3, 1), (5, 1), (9, 1)])]
    fn level_sizes_of_small_slides(#[case] w: u64, #[case] h: u64, #[case] dims: Vec<(u64, u64)>) {
        let p = pyramid(&levels(&[(1.0, w, h)]), DeepZoomOptions::default());
        assert_eq!(p.dimensions, dims);
        assert_eq!(p.dimensions, deepzoom_py_dimensions(w, h));
        assert!(p.tiles.iter().all(|&t| t == (1, 1)));
    }

    /// A slide of the largest side: 32 levels above the full one, each tile count exact.
    #[test]
    fn level_sizes_of_the_largest_slide() {
        let side = 1u64 << 31;
        let p = pyramid(&levels(&[(1.0, side, 3)]), DeepZoomOptions::default());
        assert_eq!(p.dimensions.len(), 32);
        assert_eq!(p.dimensions[31], (side, 3));
        assert_eq!(p.dimensions[0], (1, 1));
        assert_eq!(p.tiles[31], (side.div_ceil(254), 1));
    }

    /// Tile rectangles of odd sizes, with and without overlap: `(x, y, width, height)`.
    #[rstest]
    #[case::one_pixel_slide(1, 1, 254, 1, 0, 0, (0, 0, 1, 1))]
    #[case::last_column_one_pixel(255, 3, 254, 0, 1, 0, (254, 0, 1, 3))]
    #[case::first_of_two_with_overlap(255, 3, 254, 1, 0, 0, (0, 0, 255, 3))]
    #[case::last_of_two_with_overlap(255, 3, 254, 1, 1, 0, (253, 0, 2, 3))]
    #[case::one_pixel_tiles(3, 3, 1, 0, 2, 1, (2, 1, 1, 1))]
    #[case::one_pixel_tiles_with_overlap(3, 3, 1, 1, 1, 1, (0, 0, 3, 3))]
    #[case::tile_larger_than_the_slide(100, 50, u32::MAX, 3, 0, 0, (0, 0, 100, 50))]
    #[case::exact_fit(508, 254, 254, 0, 1, 0, (254, 0, 254, 254))]
    #[case::overlap_equal_to_the_tile(10, 1, 2, 2, 2, 0, (2, 0, 6, 1))]
    #[case::overlap_past_a_narrow_last_column(509, 3, 254, 4, 1, 0, (250, 0, 259, 3))]
    #[case::overlap_past_a_narrow_last_row(3, 509, 254, 4, 0, 1, (0, 250, 3, 259))]
    fn tile_rectangles(
        #[case] w: u64,
        #[case] h: u64,
        #[case] tile: u32,
        #[case] overlap: u32,
        #[case] col: u64,
        #[case] row: u64,
        #[case] rect: (u64, u64, u64, u64),
    ) {
        let p = pyramid(
            &levels(&[(1.0, w, h)]),
            DeepZoomOptions::default()
                .with_tile_size(tile)
                .with_overlap(overlap),
        );
        let top = p.dimensions.len() - 1;
        assert_eq!(p.tile_rect(top, col, row).unwrap(), rect);
    }

    /// Every tile ends inside its level, whatever the overlap. With an overlap of 0 or 1 a tile
    /// is its own pixels and the whole overlap on each side that has a neighbour, as in
    /// `deepzoom.py`.
    #[test]
    fn tiles_end_inside_their_level() {
        for (w, tile, overlap) in (1..40).flat_map(|w| {
            (1..9).flat_map(move |tile| (0..=tile).map(move |overlap| (w, tile, overlap)))
        }) {
            let p = pyramid(
                &levels(&[(1.0, w, 1)]),
                DeepZoomOptions::default()
                    .with_tile_size(tile)
                    .with_overlap(overlap),
            );
            let (t, o) = (u64::from(tile), u64::from(overlap));
            for (z, &(cols, _)) in p.tiles.iter().enumerate() {
                let size = p.dimensions[z].0;
                for col in 0..cols {
                    let (x, _, len, _) = p.tile_rect(z, col, 0).unwrap();
                    let at = format!("{w} px, tile {tile}, overlap {overlap}, {z}: {col}");
                    assert!(len > 0 && x + len <= size, "{at}: {x} + {len} past {size}");
                    if overlap < 2 {
                        let before = if col == 0 { 0 } else { o };
                        let after = if col == cols - 1 { 0 } else { o };
                        let own = t.min(size - t * col);
                        assert_eq!((x, len), (t * col - before, own + before + after), "{at}");
                    }
                }
            }
        }
    }

    /// Tiles and levels past the end of a 1000 x 600 pyramid (11 levels, 4 x 3 tiles at full
    /// resolution): errors with their exact fields.
    #[rstest]
    #[case::column(10, 4, 0, Error::InvalidRequest(InvalidRequest::DeepZoomTile { level: 10, col: 4, row: 0, cols: 4, rows: 3 }))]
    #[case::row(10, 0, 3, Error::InvalidRequest(InvalidRequest::DeepZoomTile { level: 10, col: 0, row: 3, cols: 4, rows: 3 }))]
    #[case::largest_column(10, u64::MAX, 0, Error::InvalidRequest(InvalidRequest::DeepZoomTile { level: 10, col: u64::MAX, row: 0, cols: 4, rows: 3 }))]
    #[case::coarsest_level(0, 1, 0, Error::InvalidRequest(InvalidRequest::DeepZoomTile { level: 0, col: 1, row: 0, cols: 1, rows: 1 }))]
    #[case::level(11, 0, 0, Error::InvalidRequest(InvalidRequest::DeepZoomLevel { level: 11, levels: 11 }))]
    #[case::largest_level(usize::MAX, 0, 0, Error::InvalidRequest(InvalidRequest::DeepZoomLevel { level: usize::MAX, levels: 11 }))]
    fn out_of_range_tiles(
        #[case] level: usize,
        #[case] col: u64,
        #[case] row: u64,
        #[case] want: Error,
    ) {
        let p = pyramid(&levels(&[(1.0, 1000, 600)]), DeepZoomOptions::default());
        assert_eq!(p.dimensions.len(), 11);
        let e = p.tile_rect(level, col, row).unwrap_err();
        assert_eq!(e.to_string(), want.to_string());
        let e = p.tile_region(level, col, row).unwrap_err();
        assert_eq!(e.to_string(), want.to_string());
    }

    /// The native level picked for a downsample by each selection.
    #[rstest]
    #[case::finer_exact(LevelSelection::Finer, 4.0, 1)]
    #[case::finer_just_below(LevelSelection::Finer, 3.999, 0)]
    #[case::finer_below_one(LevelSelection::Finer, 0.5, 0)]
    #[case::finer_huge(LevelSelection::Finer, 1e300, 2)]
    #[case::finer_infinite(LevelSelection::Finer, f64::INFINITY, 2)]
    #[case::within_one_percent(LevelSelection::FinerWithin(0.01), 3.97, 1)]
    #[case::within_not_enough(LevelSelection::FinerWithin(0.01), 3.95, 0)]
    #[case::within_largest_tolerance(LevelSelection::FinerWithin(f64::MAX), 1.0, 2)]
    #[case::within_zero_is_finer(LevelSelection::FinerWithin(0.0), 3.999, 0)]
    #[case::closest_up(LevelSelection::Closest, 3.0, 1)]
    #[case::closest_down(LevelSelection::Closest, 2.4, 0)]
    // a tie between 1 and 4 at 2.5: the finer one
    #[case::closest_tie(LevelSelection::Closest, 2.5, 0)]
    #[case::closest_far_above(LevelSelection::Closest, 1000.0, 2)]
    #[case::closest_below(LevelSelection::Closest, 0.1, 0)]
    fn level_selection(
        #[case] selection: LevelSelection,
        #[case] downsample: f64,
        #[case] level: usize,
    ) {
        let lv = levels(&[(1.0, 1000, 1000), (4.0, 250, 250), (16.0, 62, 62)]);
        assert_eq!(select(&lv, downsample, selection), level);
    }

    /// Tolerances that are negative or not finite are refused; `-0.0` and the largest are not.
    #[rstest]
    #[case::nan(f64::NAN, false)]
    #[case::infinite(f64::INFINITY, false)]
    #[case::minus_infinite(f64::NEG_INFINITY, false)]
    #[case::negative(-1e-300, false)]
    #[case::minus_zero(-0.0, true)]
    #[case::largest(f64::MAX, true)]
    #[case::smallest(f64::MIN_POSITIVE, true)]
    fn tolerances(#[case] t: f64, #[case] ok: bool) {
        let options =
            DeepZoomOptions::default().with_level_selection(LevelSelection::FinerWithin(t));
        let r = Pyramid::new(&levels(&[(1.0, 10, 10)]), None, &options);
        assert_eq!(r.is_ok(), ok, "{t}");
        if let Err(e) = r {
            assert!(
                matches!(e, Error::InvalidRequest(InvalidRequest::Settings(_))),
                "{e:?}"
            );
            assert!(e.to_string().contains("finite and non-negative"), "{e}");
        }
    }

    /// No native level: a corrupt slide, not a panic.
    #[test]
    fn no_level_is_refused() {
        let e = Pyramid::new(&[], None, &DeepZoomOptions::default()).unwrap_err();
        assert!(matches!(e, Error::Corrupt(_)), "{e:?}");
        assert!(e.to_string().contains("no level"), "{e}");
    }

    #[rstest]
    #[case::zero(0, 0)]
    #[case::i64_max(i64::MAX as u64, i64::MAX)]
    #[case::one_past(i64::MAX as u64 + 1, i64::MAX)]
    #[case::u64_max(u64::MAX, i64::MAX)]
    fn clamps_to_i64(#[case] v: u64, #[case] c: i64) {
        assert_eq!(clamp_i64(v), c);
    }

    #[rstest]
    #[case::negative(-5, 0)]
    #[case::i64_min(i64::MIN, 0)]
    #[case::zero(0, 0)]
    #[case::u32_max(i64::from(u32::MAX), u32::MAX)]
    #[case::one_past(i64::from(u32::MAX) + 1, u32::MAX)]
    #[case::i64_max(i64::MAX, u32::MAX)]
    fn clamps_to_u32(#[case] v: i64, #[case] c: u32) {
        assert_eq!(clamp_u32(v), c);
    }

    /// Levels past the pyramid are never composed.
    #[rstest]
    fn levels_past_the_pyramid_are_not_composed(#[values(11, 12, usize::MAX)] level: usize) {
        let p = pyramid(&levels(&[(1.0, 1000, 600)]), DeepZoomOptions::default());
        assert!(!p.composed(level));
    }
}
