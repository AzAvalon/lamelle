//! The requests a golden file records, generated from the slide's geometry and a seed. The
//! generated list is written into the file, so a check replays the file, not the generator.

/// One level as the recorder sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LevelGeom {
    pub width: u64,
    pub height: u64,
    /// Level-0 pixels per pixel of this level.
    pub downsample: f64,
    pub tile_width: u32,
    pub tile_height: u32,
}

/// A region read: `w` x `h` pixels of `level` from (`x`, `y`), in the level's pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Read {
    pub level: usize,
    pub x: i64,
    pub y: i64,
    pub w: u32,
    pub h: u32,
}

/// Random regions per level.
pub const RANDOM_READS: usize = 20;

/// Smallest and largest side of a random region.
pub const RANDOM_SIDE: (u32, u32) = (64, 2048);

/// The regions recorded for every level of a slide whose level 0 is centred on `centre` (the
/// manifest's scan point; the slide's centre when `None`):
///
/// - the three regions of the parity test around the centre;
/// - the origin, one tile-aligned tile, one region on the corner of four tiles, the last tile;
/// - one region across each edge, one wholly outside, one with a negative origin, one pixel;
/// - [`RANDOM_READS`] regions of [`RANDOM_SIDE`] pixels a side anywhere in the level.
pub fn reads(levels: &[LevelGeom], centre: Option<(f64, f64)>, seed: u64) -> Vec<Read> {
    let mut rng = SplitMix64(seed);
    let mut out = Vec::new();
    let Some(first) = levels.first() else {
        return out;
    };
    let (cx0, cy0) = centre.unwrap_or((first.width as f64 / 2.0, first.height as f64 / 2.0));
    for (level, l) in levels.iter().enumerate() {
        let (lw, lh) = (to_i64(l.width), to_i64(l.height));
        let mut push = |x: i64, y: i64, w: u32, h: u32| {
            out.push(Read { level, x, y, w, h });
        };
        // the parity test's regions (bench/tests/parity.rs), clamped into the level
        let (cx, cy) = ((cx0 / l.downsample) as i64, (cy0 / l.downsample) as i64);
        for (dx, dy, w, h) in [
            (-256, -256, 512u32, 512u32),
            (37, 101, 301, 203),
            (-613, 257, 256, 256),
        ] {
            let w = u32::try_from(u64::from(w).min(l.width)).unwrap_or(w);
            let h = u32::try_from(u64::from(h).min(l.height)).unwrap_or(h);
            let x = cx.saturating_add(dx).clamp(0, lw - i64::from(w));
            let y = cy.saturating_add(dy).clamp(0, lh - i64::from(h));
            push(x, y, w, h);
        }
        // tiles: a level without a tile size counts 256 pixel tiles
        let tw = if l.tile_width == 0 { 256 } else { l.tile_width };
        let th = if l.tile_height == 0 {
            256
        } else {
            l.tile_height
        };
        let (ti, tj) = (i64::from(tw), i64::from(th));
        let cols = lw.saturating_add(ti - 1) / ti;
        let rows = lh.saturating_add(tj - 1) / tj;
        push(0, 0, 512, 512);
        push(ti * i64::from(cols > 1), tj * i64::from(rows > 1), tw, th);
        let (kx, ky) = (
            ti.saturating_mul((cols / 2).max(1)),
            tj.saturating_mul((rows / 2).max(1)),
        );
        push(kx - ti / 2, ky - tj / 2, tw, th);
        push(
            (cols - 1).saturating_mul(ti),
            (rows - 1).saturating_mul(tj),
            tw,
            th,
        );
        // edges, outside, negative origin, one pixel
        let (mx, my) = (lw / 2, lh / 2);
        push(-32, my - 32, 64, 64);
        push(mx - 32, -32, 64, 64);
        push(lw.saturating_sub(32), my - 32, 64, 64);
        push(mx - 32, lh.saturating_sub(32), 64, 64);
        push(lw.saturating_add(100), lh.saturating_add(100), 64, 64);
        push(-100, -100, 300, 300);
        push(mx, my, 1, 1);
        for _ in 0..RANDOM_READS {
            let w = rng.between(RANDOM_SIDE.0, RANDOM_SIDE.1);
            let h = rng.between(RANDOM_SIDE.0, RANDOM_SIDE.1);
            let x = rng.below(l.width);
            let y = rng.below(l.height);
            push(to_i64(x), to_i64(y), w, h);
        }
    }
    out
}

/// A level side as `i64`: sides are far below 2^63 (the readers refuse larger levels).
fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// One set of Deep Zoom options a golden file records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DzSet {
    /// Its name in the file.
    pub name: &'static str,
    pub tile_size: u32,
    pub overlap: u32,
    /// The native level a Deep Zoom level reads: the coarsest not coarser than it (`Finer`)
    /// when true, else the default (`FinerWithin(0.01)`).
    pub finer: bool,
    /// Tiles decoded at a reduced scale where they can be (reduced reads).
    pub reduced: bool,
    /// Overview levels made from the next finer level.
    pub composed: bool,
}

/// The Deep Zoom option sets recorded: the library's defaults, the layout of `deepzoom.py`
/// and OpenSeadragon (254 px tiles, 1 px overlap, finer level), and the defaults with each of
/// the two opt-in modes the benchmark runs (reduced decoding, composed levels).
pub const DZ_SETS: [DzSet; 4] = [
    DzSet {
        name: "default",
        tile_size: 254,
        overlap: 0,
        finer: false,
        reduced: false,
        composed: false,
    },
    DzSet {
        name: "osd",
        tile_size: 254,
        overlap: 1,
        finer: true,
        reduced: false,
        composed: false,
    },
    DzSet {
        name: "reduced",
        tile_size: 254,
        overlap: 0,
        finer: false,
        reduced: true,
        composed: false,
    },
    DzSet {
        name: "composed",
        tile_size: 254,
        overlap: 0,
        finer: false,
        reduced: false,
        composed: true,
    },
];

/// Deep Zoom tiles recorded per option set.
pub const DZ_TILES: usize = 30;

/// Up to [`DZ_TILES`] tiles (level, column, row) of a Deep Zoom pyramid whose levels have
/// `grid` (columns, rows), sorted: every tile when there are no more than that; else the first
/// tile of every level, the last tile of the finest level, and seeded tiles spread over the
/// levels.
pub fn dz_tiles(grid: &[(u64, u64)], seed: u64) -> Vec<(usize, u64, u64)> {
    let total = grid
        .iter()
        .try_fold(0u64, |a, &(c, r)| a.checked_add(c.checked_mul(r)?));
    let mut out: Vec<(usize, u64, u64)> = Vec::new();
    if total.is_some_and(|t| t <= DZ_TILES as u64) {
        for (z, &(c, r)) in grid.iter().enumerate() {
            for row in 0..r {
                for col in 0..c {
                    out.push((z, col, row));
                }
            }
        }
        return out;
    }
    let add = |t: (usize, u64, u64), out: &mut Vec<_>| {
        if !out.contains(&t) && out.len() < DZ_TILES {
            out.push(t);
        }
    };
    for (z, &(c, r)) in grid.iter().enumerate() {
        if c > 0 && r > 0 {
            add((z, 0, 0), &mut out);
        }
    }
    if let Some(&(c, r)) = grid.last()
        && c > 0
        && r > 0
    {
        add((grid.len() - 1, c - 1, r - 1), &mut out);
    }
    let mut rng = SplitMix64(seed ^ 0x6a09_e667_f3bc_c908);
    let levels: Vec<usize> = (0..grid.len())
        .filter(|&z| grid[z].0 > 0 && grid[z].1 > 0)
        .collect();
    // a bounded number of draws: duplicates are skipped, not retried forever
    for k in 0..DZ_TILES * 8 {
        if out.len() >= DZ_TILES || levels.is_empty() {
            break;
        }
        let z = levels[k % levels.len()];
        let (c, r) = grid[z];
        add((z, rng.below(c), rng.below(r)), &mut out);
    }
    out.sort_unstable();
    out
}

/// SplitMix64: a small, well-mixed generator whose sequence is fixed by its seed.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A value in `0..n` (0 when `n` is 0).
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }

    /// A value in `lo..=hi`.
    fn between(&mut self, lo: u32, hi: u32) -> u32 {
        let span = u64::from(hi - lo) + 1;
        lo + u32::try_from(self.below(span)).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::{DZ_TILES, LevelGeom, RANDOM_READS, RANDOM_SIDE, dz_tiles, reads};

    fn level(width: u64, height: u64, downsample: f64, tile: u32) -> LevelGeom {
        LevelGeom {
            width,
            height,
            downsample,
            tile_width: tile,
            tile_height: tile,
        }
    }

    /// The same geometry and seed give the same requests; another seed other random ones.
    #[test]
    fn requests_are_fixed_by_the_seed() {
        let levels = [level(18_088, 19_955, 1.0, 256), level(4522, 4988, 4.0, 256)];
        let a = reads(&levels, None, 1);
        assert_eq!(a, reads(&levels, None, 1));
        assert_ne!(a, reads(&levels, None, 2));
        // 14 fixed regions and the random ones, per level
        assert_eq!(a.len(), 2 * (14 + RANDOM_READS));
        for r in &a {
            assert!(r.w >= 1 && r.h >= 1 && r.w <= RANDOM_SIDE.1 && r.h <= RANDOM_SIDE.1);
        }
    }

    /// The fixed regions land where they say: the last tile, the four-tile corner, outside.
    #[test]
    fn fixed_regions_are_placed() {
        let a = reads(&[level(1000, 700, 1.0, 256)], None, 1);
        // the last tile of a 4 x 3 grid
        assert!(a.contains(&super::Read {
            level: 0,
            x: 768,
            y: 512,
            w: 256,
            h: 256
        }));
        // the corner of tiles (1, 0), (2, 0), (1, 1), (2, 1)
        assert!(a.contains(&super::Read {
            level: 0,
            x: 384,
            y: 128,
            w: 256,
            h: 256
        }));
        assert!(a.iter().any(|r| r.x == 1100 && r.y == 800));
    }

    /// Tiny levels (1 x 1, no tile size) give requests without overflow or panic.
    #[test]
    fn tiny_levels_are_fine() {
        let a = reads(
            &[level(1, 1, 1.0, 0), level(1, 1, 2.0, 0)],
            Some((0.0, 0.0)),
            7,
        );
        assert_eq!(a.len(), 2 * (14 + RANDOM_READS));
        assert!(reads(&[], None, 1).is_empty());
    }

    /// Small pyramids record every tile; large ones a fixed, sorted, distinct selection.
    #[test]
    fn dz_tile_selection() {
        let small = [(1, 1), (1, 1), (2, 2), (3, 2)];
        assert_eq!(dz_tiles(&small, 1).len(), 12);
        let big = [(1, 1), (1, 1), (2, 1), (3, 2), (6, 4), (12, 8), (24, 16)];
        let t = dz_tiles(&big, 1);
        assert_eq!(t.len(), DZ_TILES);
        assert_eq!(t, dz_tiles(&big, 1));
        let mut d = t.clone();
        d.dedup();
        assert_eq!(d, t, "sorted and distinct");
        assert!(
            t.contains(&(6, 23, 15)),
            "the last tile of the finest level"
        );
        for z in 0..big.len() {
            assert!(t.contains(&(z, 0, 0)), "first tile of level {z}");
        }
        // overflowing counts do not panic
        let huge = [(u64::MAX, u64::MAX), (u64::MAX, 2)];
        assert_eq!(dz_tiles(&huge, 3).len(), DZ_TILES);
    }
}
