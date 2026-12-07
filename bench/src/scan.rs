//! The regions a benchmark reads: a DeepZoom scan, `window` x `window` tiles of `tile` pixels at
//! the level closest to `mpp` microns per pixel, around a point of the slide (the read pattern of
//! a viewer or of a tiling job).
//!
//! Every workload (scans, the viewer and random reads of `lamelle-bench`) reads Deep Zoom tiles the
//! same way, [`dz_region`]: the tile of a power-of-two downsample is the region of the stored
//! level that covers it, read as stored (not resized), so that every library does the same work.

/// Size and downsample of one level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LevelInfo {
    pub width: u64,
    pub height: u64,
    pub downsample: f64,
}

/// One read: the same region in level-0 coordinates (OpenSlide) and level coordinates
/// (lamelle).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Region {
    pub level: u32,
    pub x0: i64,
    pub y0: i64,
    pub x: i64,
    pub y: i64,
    pub w: u32,
    pub h: u32,
    /// The Deep Zoom tile the region is read for ([`dz_region`]), for lamelle's Deep Zoom reads.
    pub dz: Option<DzTile>,
}

/// A Deep Zoom tile: (`col`, `row`) of `tile` px tiles at downsample 2^`shift`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DzTile {
    pub tile: u32,
    pub shift: u32,
    pub col: i64,
    pub row: i64,
}

/// A scan: DeepZoom tiles of `tile` pixels at about `mpp` microns per pixel, `window` x
/// `window` of them.
#[derive(Clone, Copy, Debug)]
pub struct Scan {
    pub tile: u32,
    pub mpp: f64,
    pub window: u64,
}

/// The Deep Zoom downsample (a power of two) closest to `mpp` microns per pixel on a slide of
/// `mpp0` microns per level-0 pixel (0.25 when the slide does not say).
pub fn dz_downsample(mpp0: Option<f64>, mpp: f64) -> f64 {
    let mpp0 = mpp0.filter(|m| *m > 0.0).unwrap_or(0.25);
    2f64.powi((mpp / mpp0).max(1.0).log2().round() as i32)
}

/// The level a Deep Zoom tile of downsample `dz` is read from: the coarsest level whose
/// downsample is at most `dz` (within 1 %, for downsamples such as 4.0001).
pub fn level_for(levels: &[LevelInfo], dz: f64) -> usize {
    levels
        .iter()
        .rposition(|l| l.downsample <= dz * 1.01)
        .unwrap_or(0)
}

/// The read of Deep Zoom tile (`col`, `row`) of `tile` pixels at downsample `dz`: the region of
/// level [`level_for`] covering it, clipped to the level.
pub fn dz_region(levels: &[LevelInfo], dz: f64, tile: u32, col: i64, row: i64) -> Region {
    let level = level_for(levels, dz);
    let l = levels[level];
    let span0 = f64::from(tile) * dz;
    let x0 = (col as f64 * span0) as i64;
    let y0 = (row as f64 * span0) as i64;
    let (x, y) = (
        (x0 as f64 / l.downsample) as i64,
        (y0 as f64 / l.downsample) as i64,
    );
    let side = (span0 / l.downsample).ceil() as i64;
    let w = side.min(l.width as i64 - x).max(1) as u32;
    let h = side.min(l.height as i64 - y).max(1) as u32;
    Region {
        level: level as u32,
        x0,
        y0,
        x,
        y,
        w,
        h,
        dz: Some(DzTile {
            tile,
            shift: dz.max(1.0).log2().round() as u32,
            col,
            row,
        }),
    }
}

/// The Deep Zoom tiles (column, row) of `scan` at downsample `dz` on a slide of `w0` x `h0`
/// level-0 pixels: the window around `centre` (default the slide centre), column by column
/// (DeepZoom order).
pub fn scan_tiles(
    w0: f64,
    h0: f64,
    dz: f64,
    scan: Scan,
    centre: Option<(f64, f64)>,
) -> Vec<(i64, i64)> {
    let span0 = f64::from(scan.tile) * dz;
    let (cols, rows) = ((w0 / span0).ceil() as i64, (h0 / span0).ceil() as i64);
    let (cx, cy) = centre.unwrap_or((w0 / 2.0, h0 / 2.0));
    let half = scan.window as i64 / 2;
    let c_lo = ((cx / span0) as i64 - half).clamp(0, (cols - scan.window as i64).max(0));
    let r_lo = ((cy / span0) as i64 - half).clamp(0, (rows - scan.window as i64).max(0));
    let mut out = Vec::new();
    for col in c_lo..(c_lo + scan.window as i64).min(cols) {
        for row in r_lo..(r_lo + scan.window as i64).min(rows) {
            out.push((col, row));
        }
    }
    out
}

/// The regions of `scan` on a slide with these levels, column by column (DeepZoom order).
pub fn plan(
    levels: &[LevelInfo],
    mpp0: Option<f64>,
    scan: Scan,
    centre: Option<(f64, f64)>,
) -> Vec<Region> {
    // DeepZoom levels halve the slide: the scan uses the one closest to the target resolution
    let dz = dz_downsample(mpp0, scan.mpp);
    let (w0, h0) = (levels[0].width as f64, levels[0].height as f64);
    scan_tiles(w0, h0, dz, scan, centre)
        .into_iter()
        .map(|(col, row)| dz_region(levels, dz, scan.tile, col, row))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svs() -> Vec<LevelInfo> {
        [
            (40000, 30000, 1.0),
            (10000, 7500, 4.0001),
            (2500, 1875, 16.0005),
        ]
        .map(|(width, height, downsample)| LevelInfo {
            width,
            height,
            downsample,
        })
        .to_vec()
    }

    #[test]
    fn level_and_tile_geometry() {
        let levels = svs();
        assert_eq!(dz_downsample(Some(0.25), 4.0), 16.0);
        assert_eq!(dz_downsample(Some(0.25), 0.5), 2.0);
        assert_eq!(dz_downsample(None, 0.1), 1.0);
        // 4.0001 is within 1 % of 4
        assert_eq!(level_for(&levels, 4.0), 1);
        assert_eq!(level_for(&levels, 2.0), 0);
        let r = dz_region(&levels, 2.0, 224, 3, 5);
        assert_eq!(
            (r.level, r.x0, r.y0, r.x, r.y, r.w, r.h),
            (0, 1344, 2240, 1344, 2240, 448, 448)
        );
        // clipped at the right edge of the level
        let r = dz_region(&levels, 16.0, 512, 4, 0);
        assert_eq!((r.level, r.x, r.w), (2, 2047, 453));
    }

    #[test]
    fn scan_is_column_major_and_centred() {
        let levels = svs();
        let s = Scan {
            tile: 224,
            mpp: 0.5,
            window: 4,
        };
        let r = plan(&levels, Some(0.25), s, None);
        assert_eq!(r.len(), 16);
        assert_eq!(
            (r[0].x0, r[1].x0, r[4].x0),
            (r[0].x0, r[0].x0, r[0].x0 + 448)
        );
        assert_eq!(r[1].y0 - r[0].y0, 448);
    }
}
