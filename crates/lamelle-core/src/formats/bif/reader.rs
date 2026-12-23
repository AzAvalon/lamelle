//! The BIF levels: plain tile grids, or level-0 tiles placed on the stitching lattice, each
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

/// The items of level `l`: every level-0 tile of every area at its place at this level (its
/// joints' place, or the mean lattice), rounded to the nearest pixel, its part of the level's
/// TIFF tile (`spt` level-0 tiles to a TIFF tile per axis). In OpenSlide's paint order:
/// sorted by row, then column, so the tile below or to the right is painted last and shows
/// where tiles overlap. `adv` is the mean advance and `tile` the level-0 tile size.
pub(super) fn items(
    l: &BifLevel,
    areas: &[Area],
    adv: (f64, f64),
    tile: (u32, u32),
) -> Vec<Placed> {
    let g = l.img.grid();
    let (tw, th) = (f64::from(tile.0), f64::from(tile.1));
    let (ax, ay) = (adv.0 / l.ds, adv.1 / l.ds);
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
    let mut todo: Vec<(i64, i64, i64, i64)> = Vec::new();
    for a in areas {
        #[allow(
            clippy::cast_precision_loss,
            reason = "the placement arithmetic, in f64"
        )]
        let off_x = (a.x - a.start_col as f64 * adv.0) / l.ds;
        #[allow(
            clippy::cast_precision_loss,
            reason = "the placement arithmetic, in f64"
        )]
        let off_y = (a.y - a.start_row as f64 * adv.1) / l.ds;
        for r in 0..a.down {
            let row = a.start_row.saturating_add(r);
            for c in 0..a.across {
                let col = a.start_col.saturating_add(c);
                let (px, py) = if a.placed.is_some() {
                    let (dx, dy) = a.offset(c, r, adv);
                    ((a.x + dx) / l.ds, (a.y + dy) / l.ds)
                } else {
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "the placement arithmetic, in f64"
                    )]
                    let at = (col as f64 * ax + off_x, row as f64 * ay + off_y);
                    at
                };
                todo.push((row, col, round_i64(px), round_i64(py)));
            }
        }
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
            sw.min(g.tile.w.saturating_sub(sx)),
            sh.min(g.tile.h.saturating_sub(sy)),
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
