//! The BIF levels: plain tile grids, or the level-0 tiles where the stitching places them, each
//! the part of a TIFF tile of the level that holds it.

use super::stitching::Area;
use crate::{
    core::{
        geom::{Point, Rect},
        source::Placed,
    },
    formats::tiff::TiffImage,
};

pub(super) struct BifLevel {
    pub(super) img: TiffImage,
    pub(super) ds: f64,
    /// Level-0 tiles packed in one tile of this level's TIFF, per axis.
    pub(super) spt: u64,
    pub(super) width: u64,
    pub(super) height: u64,
}

/// An `f64` rounded to the nearest whole value, as an integer: saturating, NaN 0.
#[allow(
    clippy::cast_possible_truncation,
    reason = "a saturating conversion of a rounded value"
)]
fn round_i64(v: f64) -> i64 {
    v.round() as i64
}

/// The items of level `l`: every level-0 tile of every area at its place at this level, rounded to
/// the nearest pixel, its part of the level's TIFF tile (`spt` level-0 tiles to a TIFF tile per
/// axis), without the padding past the level's TIFF image. In OpenSlide's paint order: sorted by
/// row, then column, so the tile below or to the right is painted last and shows where tiles
/// overlap. `tile` is the level-0 tile size.
pub(super) fn items(l: &BifLevel, areas: &[Area], tile: (u32, u32)) -> Vec<Placed> {
    let g = l.img.grid();
    let (tw, th) = (f64::from(tile.0), f64::from(tile.1));
    let spt = l.spt.max(1);
    // source sub-rectangle of a level-0 tile inside this level's TIFF tile: within the tile
    // side, a u32
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "fractions of a tile side, rounded"
    )]
    let sub = |i: u64, size: f64| -> (u32, u32) {
        let a = ((i % spt) as f64 * size / spt as f64).round() as u32;
        let b = (((i % spt) + 1) as f64 * size / spt as f64).round() as u32;
        (a, b.saturating_sub(a))
    };
    // the pixels of the TIFF tile `i` of an axis that are in the image: the rest is padding
    let inside = |i: u64, side: u32, extent: u64| -> u32 {
        let left = extent.saturating_sub(i.saturating_mul(u64::from(side)));
        u32::try_from(left).unwrap_or(u32::MAX).min(side)
    };
    let mut todo: Vec<(i64, i64, i64, i64)> = Vec::new();
    for a in areas {
        todo.extend(a.tiles().map(|(c, r, (dx, dy))| {
            (
                a.start_row.saturating_add(r),
                a.start_col.saturating_add(c),
                round_i64((a.x + dx) / l.ds),
                round_i64((a.y + dy) / l.ds),
            )
        }));
    }
    // OpenSlide shows the bottom-right tile where tiles overlap: paint it last
    todo.sort_unstable();
    let mut out = Vec::with_capacity(todo.len());
    for (row, col, px, py) in todo {
        // a tile left of or above the grid is in no TIFF tile
        let (Ok(col), Ok(row)) = (u64::try_from(col), u64::try_from(row)) else {
            continue;
        };
        let (pc, pr) = (col / spt, row / spt);
        if pc >= g.cols() || pr >= g.rows() {
            continue;
        }
        let (sx, sw) = sub(col, tw);
        let (sy, sh) = sub(row, th);
        let (sw, sh) = (
            sw.min(inside(pc, g.tile.w, g.extent.w).saturating_sub(sx)),
            sh.min(inside(pr, g.tile.h, g.extent.h).saturating_sub(sy)),
        );
        if sw == 0 || sh == 0 {
            continue;
        }
        out.push(Placed {
            dst: Rect::new(px, py, sw, sh),
            src: Point {
                x: i64::from(sx),
                y: i64::from(sy),
            },
            // within the grid: at most its tile count
            chunk: pr.saturating_mul(g.cols()).saturating_add(pc),
        });
    }
    out
}
