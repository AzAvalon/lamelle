//! What an Aperio level does not read from its tiles: tiles stored empty, the coarser tiles
//! built from them (often corrupt), and tiles whose JPEG marker the scanner overwrote. The
//! level's index says the first two are not stored; the third decode as absent (the level's
//! JPEG codec checks the marker, `overwritten_absent`). The level's `Missing::Derive` draws them
//! all from the next finer level, box-filtered.

use std::{collections::HashSet, sync::Arc};

use smallvec::SmallVec;

use crate::{
    core::{
        chunk::Chunk,
        error::{Error, InvalidRequest, Result},
        geom::{Grid, Rect, Size},
        pixel::SampleLayout,
        plan::{Need, PlanError, TableId, Tables},
        source::{BlobId, ChunkIndex, DecodeCx, DerivedKey, Input, Loc, Synthesize},
    },
    formats::tiff::TiffImage,
};

/// The table under which a level's missing tiles are kept: no TIFF tag is this large.
const MISSING: u32 = 0x1_0000;

/// Tiles `first..=last` of a coarser level (side `lb`, tiles `tb`) whose pixels are made from
/// tile `i` of the next finer one (side `la`, tiles `ta`), by pixels. Aperio levels are a whole
/// downsample of the finer one with the remainder cut (18088 x 19955 over 4522 x 4988): coarser
/// pixel j is finer pixels r * j .. r * (j + 1), r the side ratio rounded.
pub(super) fn cover(i: u64, ta: u32, la: u64, lb: u64, tb: u32) -> (u64, u64) {
    // u128: no product of u64 sides and u32 tiles overflows
    let (i, ta, la, lb, tb) = (
        u128::from(i),
        u128::from(ta),
        u128::from(la),
        u128::from(lb.max(1)),
        u128::from(tb.max(1)),
    );
    let r = ((2 * la + lb) / (2 * lb)).max(1);
    let x0 = i * ta / r;
    let x1 = ((i + 1) * ta).min(la).div_ceil(r).max(x0 + 1);
    // tile numbers of a u64 side: within u64
    let narrow = |v: u128| u64::try_from(v).unwrap_or(u64::MAX);
    (narrow(x0 / tb), narrow((x1 - 1) / tb))
}

/// Marks in `set` the tiles of `b` covering the tiles `finer` of the next finer level `a`.
pub(super) fn mark_coarser(finer: &HashSet<u64>, a: &Grid, b: &Grid, set: &mut HashSet<u64>) {
    let (cols, rows) = (b.cols(), b.rows());
    let a_cols = a.cols().max(1);
    for &t in finer {
        let (col, row) = (t % a_cols, t / a_cols);
        let (c0, c1) = cover(col, a.tile.w, a.extent.w, b.extent.w, b.tile.w);
        let (r0, r1) = cover(row, a.tile.h, a.extent.h, b.extent.h, b.tile.h);
        // Aperio levels are 4x smaller with tiles of one size: one coarser tile a side (two for
        // levels of other tile sizes); a crafted ratio would mark whole rows per tile
        if c1 - c0 > 1 || r1 - r0 > 1 {
            continue;
        }
        for pr in r0..=r1.min(rows.saturating_sub(1)) {
            for pc in c0..=c1.min(cols.saturating_sub(1)) {
                set.insert(pr.saturating_mul(cols).saturating_add(pc));
            }
        }
    }
}

/// A finer level whose tile table does not load (corrupt, or a feature
/// it does not read) carries nothing to the coarser level, which reads on; other errors (I/O,
/// limits, a table not at hand yet) fail the coarser level too.
pub(super) fn carries_nothing(e: &PlanError) -> bool {
    matches!(
        e,
        PlanError::Fail(Error::Corrupt(_) | Error::Unsupported { .. })
    )
}

/// The tiled levels of one Aperio slide, finest first, as the indexes of all levels see them.
pub(super) struct Chain {
    blob: BlobId,
    levels: Vec<TiffImage>,
}

impl Chain {
    pub(super) fn new(blob: BlobId, levels: Vec<TiffImage>) -> Chain {
        Chain { blob, levels }
    }

    /// Tiles of `level` stored empty, and the tiles of it built from the missing tiles of the
    /// next finer level. Found once per slide and kept with the tables.
    fn missing(
        &self,
        t: &Tables<'_>,
        level: u16,
    ) -> std::result::Result<Arc<HashSet<u64>>, PlanError> {
        let id = TableId {
            image: 0,
            level,
            tag: MISSING,
        };
        t.parsed::<HashSet<u64>>(id, |t| {
            // the tables of this level and of every finer one, asked in one round: asked as the
            // recursion below meets them, each would cost a round, and a deep pyramid read cold
            // would pass `plan_rounds`
            let mut wants = SmallVec::new();
            for k in 0..=level {
                match self.image(k)?.load_table(self.blob, 0, k, t) {
                    Err(PlanError::Need(n)) => wants.extend(n.wants),
                    // another read loads it: this one waits
                    Err(e @ PlanError::Wait(_)) => return Err(e),
                    // loaded, or failing: the walk below meets the error where it matters
                    Ok(()) | Err(PlanError::Fail(_)) => {}
                }
            }
            if !wants.is_empty() {
                return Err(PlanError::Need(Need { wants }));
            }
            let img = self.image(level)?;
            let mut set: HashSet<u64> = img
                .empty_tiles(self.blob, 0, level, t)?
                .into_iter()
                .collect();
            if let Some(finer) = level.checked_sub(1) {
                match self.missing(t, finer) {
                    Ok(f) => mark_coarser(&f, &self.image(finer)?.grid(), &img.grid(), &mut set),
                    Err(e) if carries_nothing(&e) => {}
                    Err(e) => return Err(e),
                }
            }
            let weight = set.len().saturating_mul(16).saturating_add(64);
            Ok((set, weight))
        })
    }

    fn image(&self, level: u16) -> std::result::Result<&TiffImage, PlanError> {
        self.levels.get(usize::from(level)).ok_or_else(|| {
            PlanError::Fail(crate::core::error::corrupt(
                crate::core::error::CorruptKind::OutOfRange,
                format!("Aperio level {level} of {}", self.levels.len()),
            ))
        })
    }
}

/// A level's TIFF index, which also says "not stored" for the tiles of [`Chain::missing`]:
/// Aperio draws them from the finer level.
pub(super) struct AperioIndex {
    inner: Arc<dyn ChunkIndex>,
    chain: Arc<Chain>,
    level: u16,
}

impl AperioIndex {
    pub(super) fn new(inner: Arc<dyn ChunkIndex>, chain: Arc<Chain>, level: u16) -> AperioIndex {
        AperioIndex {
            inner,
            chain,
            level,
        }
    }
}

impl ChunkIndex for AperioIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        let missing = self.chain.missing(t, self.level)?;
        let stored: Vec<u64> = chunks
            .iter()
            .copied()
            .filter(|c| !missing.contains(c))
            .collect();
        let mut found = Vec::with_capacity(stored.len());
        self.inner.locate_many(&stored, t, &mut found)?;
        let mut found = found.into_iter();
        for c in chunks {
            out.push(if missing.contains(c) {
                None
            } else {
                found.next().flatten()
            });
        }
        Ok(())
    }
}

/// A tile of an Aperio level drawn from the next finer level: each pixel the mean of the finer
/// pixels it covers that hold data, white where none does.
pub(super) struct Rebuild {
    finer: Grid,
    grid: Grid,
    finer_level: u16,
    decode_pixels: u64,
}

impl Rebuild {
    pub(super) fn new(finer: Grid, grid: Grid, finer_level: u16, decode_pixels: u64) -> Rebuild {
        Rebuild {
            finer,
            grid,
            finer_level,
            decode_pixels,
        }
    }

    /// The side ratios to the finer level.
    #[allow(
        clippy::cast_precision_loss,
        reason = "float arithmetic, kept for its pixels"
    )]
    fn ratios(&self) -> (f64, f64) {
        (
            self.finer.extent.w as f64 / self.grid.extent.w as f64,
            self.finer.extent.h as f64 / self.grid.extent.h as f64,
        )
    }

    /// The finer window a tile at `piece` is drawn from, or `None` when it is not drawn: levels
    /// far smaller than the one before (a crafted ratio would size the window from it), and
    /// tiles or windows past `decode_pixels`.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "float arithmetic, bounded by the ratio and pixel checks before it"
    )]
    fn window(&self, piece: Rect) -> Option<Rect> {
        let (rx, ry) = self.ratios();
        let (tw, th) = (self.grid.tile.w, self.grid.tile.h);
        let src_px = (f64::from(tw) * rx + 2.0) * (f64::from(th) * ry + 2.0);
        let max_px = self.decode_pixels;
        if !(rx <= 64.0 && ry <= 64.0)
            || u64::from(tw) * u64::from(th) > max_px
            || src_px > max_px as f64
        {
            return None;
        }
        let (tx, ty) = (piece.x as f64, piece.y as f64);
        let sx0 = (tx * rx).floor() as i64;
        let sy0 = (ty * ry).floor() as i64;
        let sw = ((f64::from(tw) * rx).ceil() as u32) + 2;
        let sh = ((f64::from(th) * ry).ceil() as u32) + 2;
        Some(Rect::new(sx0, sy0, sw, sh))
    }

    /// `piece` is a whole tile of the level: its rectangle at full resolution.
    fn is_tile(&self, piece: Rect) -> bool {
        let (tw, th) = (i64::from(self.grid.tile.w), i64::from(self.grid.tile.h));
        piece.x >= 0
            && piece.y >= 0
            && piece.x % tw.max(1) == 0
            && piece.y % th.max(1) == 0
            && piece.size()
                == Size {
                    w: self.grid.tile.w,
                    h: self.grid.tile.h,
                }
    }
}

impl Synthesize for Rebuild {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        for (index, _) in self.grid.cover(rect) {
            let cols = self.grid.cols().max(1);
            let (col, row) = (index % cols, index / cols);
            let x =
                i64::try_from(col.saturating_mul(u64::from(self.grid.tile.w))).unwrap_or(i64::MAX);
            let y =
                i64::try_from(row.saturating_mul(u64::from(self.grid.tile.h))).unwrap_or(i64::MAX);
            out.push(Rect::new(x, y, self.grid.tile.w, self.grid.tile.h));
        }
    }

    fn key(&self, piece: Rect) -> DerivedKey {
        let (tw, th) = (
            i64::from(self.grid.tile.w).max(1),
            i64::from(self.grid.tile.h).max(1),
        );
        let (col, row) = (
            u64::try_from(piece.x / tw).unwrap_or(0),
            u64::try_from(piece.y / th).unwrap_or(0),
        );
        DerivedKey::Chunk(row.saturating_mul(self.grid.cols()).saturating_add(col))
    }

    fn inputs(&self, piece: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        // a whole tile at full resolution only: the executor refuses a reduced read of a window
        // holding a missing tile, and draws an overwritten one at full size, then shrinks it
        if !self.is_tile(piece) {
            return Err(PlanError::Fail(InvalidRequest::Reduce { shift: 0 }.into()));
        }
        Ok(self
            .window(piece)
            .map(|rect| Input::Read {
                level: self.finer_level,
                rect,
                alpha: true,
                reduce: 0,
                fallback: false,
            })
            .into_iter()
            .collect())
    }

    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "float arithmetic; every index is clamped to the window first"
    )]
    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        // not drawn: nothing painted, as an empty tile
        let Some(win) = self.window(piece) else {
            return Ok(Chunk::Absent);
        };
        let Some(Chunk::U8 {
            data: src,
            layout,
            size,
        }) = got.first().map(Arc::as_ref)
        else {
            return Ok(Chunk::Absent);
        };
        if layout.channels != 4 || *size != win.size() {
            return Err(crate::core::error::corrupt(
                crate::core::error::CorruptKind::Inconsistent,
                "a rebuilt Aperio tile got another window than it asked for",
            ));
        }
        let (rx, ry) = self.ratios();
        let (tw, th) = (self.grid.tile.w as usize, self.grid.tile.h as usize);
        let (sw, sh) = (win.w, win.h);
        let (sx0, sy0) = (win.x, win.y);
        let (tx, ty) = (piece.x as f64, piece.y as f64);
        // the tile is within `decode_pixels` (`window`): its bytes fit usize
        let mut out = vec![255u8; tw * th * 3];
        for y in 0..th {
            let a =
                (((ty + y as f64) * ry).floor() as i64 - sy0).clamp(0, i64::from(sh) - 1) as usize;
            let b = (((ty + y as f64 + 1.0) * ry).floor() as i64 - sy0)
                .clamp(a as i64 + 1, i64::from(sh)) as usize;
            for x in 0..tw {
                let l = (((tx + x as f64) * rx).floor() as i64 - sx0).clamp(0, i64::from(sw) - 1)
                    as usize;
                let r = (((tx + x as f64 + 1.0) * rx).floor() as i64 - sx0)
                    .clamp(l as i64 + 1, i64::from(sw)) as usize;
                let (mut acc, mut n) = ([0u32; 3], 0u32);
                for yy in a..b {
                    for xx in l..r {
                        let at = (yy * sw as usize + xx) * 4;
                        let Some(px) = src.get(at..at + 4) else {
                            continue;
                        };
                        if px[3] == 255 {
                            acc[0] += u32::from(px[0]);
                            acc[1] += u32::from(px[1]);
                            acc[2] += u32::from(px[2]);
                            n += 1;
                        }
                    }
                }
                if n > 0 {
                    let o = (y * tw + x) * 3;
                    for k in 0..3 {
                        out[o + k] = ((acc[k] + n / 2).checked_div(n).unwrap_or(255)) as u8;
                    }
                }
            }
        }
        Ok(Chunk::U8 {
            size: Size {
                w: self.grid.tile.w,
                h: self.grid.tile.h,
            },
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&out),
        })
    }
}
