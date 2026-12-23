//! The wavelet pyramid: codeblocks decoded into the cache, and the synthesis of any rectangle of
//! a level from the codeblocks of the scales above it.
//!
//! Samples of scale `s` (tile-grid coordinates: tile `x` holds samples `256x..256x+256`) are one
//! 5/3 synthesis step from the coefficients of scale `s`: LL (the samples of scale `s+1`, or the
//! LL codeblocks at the top scale) and H (the codeblocks of scale `s`), 128 per tile and band. A
//! rectangle of samples depends on a slightly larger window of coefficients ([`Rect::window`]),
//! itself a rectangle of samples of the scale above: a read synthesizes, from the top scale down,
//! only the windows its rectangle depends on, and decodes only the codeblocks they overlap. Whole
//! tiles would need the 3x3 neighbourhood of every tile at every scale: 25 codeblocks per scale
//! for a cold 512 px read at level 0, where windows overlap 9, then 4, then 1 to 4. The cache
//! keeps decoded codeblocks (the costly part) and each synthesized chunk of a level
//! ([`IsyntaxLevel`]); the steps above a chunk are synthesized again for each chunk not cached.
//!
//! The coefficients are those of the Philips SDK's tile-by-tile reconstruction: a cell (the
//! 128x128 coefficients of one tile and scale) that does not exist has LL (255, 0, 0) and H 0,
//! and so has the LL of a cell whose parent tile does not exist.

use std::{cell::RefCell, collections::HashMap, sync::Arc};

use bytes::Bytes;
use smallvec::SmallVec;

use crate::core::{
    ability::Ability,
    buf::append_with,
    chunk::{Chunk, ChunkKind},
    cursor::saturating_usize,
    error::{CodecName, Result, bail},
    geom::{Rect as Px, Size},
    pixel::SampleLayout,
    plan::{PlanError, Tables},
    source::{
        BlobId, ChunkDecoder, Codec, DecodeCx, DecodeReq, DerivedKey, FrameInfo, Input, Loc,
        Synthesize,
    },
};

use super::{
    codeblocks::{B, T, tkey},
    hulsken,
    reader::Header,
    wavelet::idwt_2d,
};

const DUMMY_LL: [i16; 3] = [255, 0, 0];
/// Largest codeblock read (a damaged index must not allocate gigabytes), within
/// `Limits::tile_bytes` too.
pub(super) const MAX_CODEBLOCK: u64 = 64 << 20;

/// Bands of a cached unit of coefficients: the H planes of a tile, or a top-scale LL.
const BAND_H: u8 = 0;
const BAND_LL: u8 = 1;
/// Largest side of the rectangle one synthesis covers: larger reads are cut into chunks (bounded
/// buffers; synthesized in parallel while the pool has idle cores).
const CHUNK_LEN: usize = 1024;
const CHUNK: i64 = CHUNK_LEN as i64;
/// Coefficients a window keeps beyond those its samples depend on.
const MARGIN: i64 = 1;

thread_local! {
    /// Synthesis buffers: coefficients, samples, one row of lifting.
    static SCRATCH: RefCell<(Vec<i16>, Vec<i16>, Vec<i32>)> =
        const { RefCell::new((Vec::new(), Vec::new(), Vec::new())) };
    /// The samples of the last two steps of a synthesis (one is the LL of the other).
    static PLANES: RefCell<(Vec<i16>, Vec<i16>)> = const { RefCell::new((Vec::new(), Vec::new())) };
}

/// `[x0, x1) x [y0, y1)`, in samples or coefficients of one scale (tile-grid coordinates).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Rect {
    pub(super) x0: i64,
    pub(super) y0: i64,
    pub(super) x1: i64,
    pub(super) y1: i64,
}

/// `to - from` for two coordinates of a read's rectangle or of a window around it (`from <=
/// to`): at most a region's or a cell's side, so it fits `usize` on every target. Saturates (a
/// bounds panic after, never a truncated offset) should that ever not hold.
#[inline]
pub(super) fn dist(from: i64, to: i64) -> usize {
    debug_assert!(from <= to, "dist({from}, {to})");
    saturating_usize(to - from)
}

impl Rect {
    pub(super) fn w(&self) -> usize {
        dist(self.x0, self.x1)
    }

    pub(super) fn h(&self) -> usize {
        dist(self.y0, self.y1)
    }

    fn intersect(&self, o: &Rect) -> Option<Rect> {
        let r = Rect {
            x0: self.x0.max(o.x0),
            y0: self.y0.max(o.y0),
            x1: self.x1.min(o.x1),
            y1: self.y1.min(o.y1),
        };
        (r.x0 < r.x1 && r.y0 < r.y1).then_some(r)
    }

    /// The coefficients (of each band) whose synthesis gives these samples exactly. Sample `g` is
    /// position `g - 1` of the interleaved sequence (low coefficients on odd positions): it
    /// depends on coefficients `(g - 2) / 2 ..= (g + 1) / 2` (rounded down). A step is inexact
    /// only at the first and the last two positions of its window, which the bounds exclude.
    fn window(&self) -> Rect {
        let lo = |v: i64| (v - 2).div_euclid(2) - MARGIN;
        let hi = |v: i64| v.div_euclid(2) + 1 + MARGIN;
        Rect {
            x0: lo(self.x0),
            y0: lo(self.y0),
            x1: hi(self.x1),
            y1: hi(self.y1),
        }
    }

    /// The cells (`size` x `size` blocks of the grid) it overlaps, with their part of it.
    pub(super) fn cells(&self, size: i64) -> impl Iterator<Item = (i64, i64, Rect)> + '_ {
        let (cx0, cx1) = (self.x0.div_euclid(size), (self.x1 - 1).div_euclid(size));
        let (cy0, cy1) = (self.y0.div_euclid(size), (self.y1 - 1).div_euclid(size));
        (cy0..=cy1).flat_map(move |cy| {
            (cx0..=cx1).map(move |cx| {
                let cell = Rect {
                    x0: cx * size,
                    y0: cy * size,
                    x1: (cx + 1) * size,
                    y1: (cy + 1) * size,
                };
                (cx, cy, cell.intersect(self).unwrap())
            })
        })
    }
}

/// The decoded codeblocks a synthesis reads, held for its duration.
type Blocks = HashMap<Need, Arc<Chunk>>;

/// A codeblock a synthesis reads: the H bands of a tile of a scale, or a top-scale LL.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Need {
    H(u32, i64, i64),
    Ll(i64, i64),
}

impl Header {
    pub(super) fn grid(&self, s: u32) -> (i64, i64) {
        ((self.grid0.0 >> s) as i64, (self.grid0.1 >> s) as i64)
    }

    pub(super) fn exists(&self, s: u32, x: i64, y: i64) -> bool {
        let (gw, gh) = self.grid(s);
        x >= 0 && y >= 0 && x < gw && y < gh && self.tiles.contains_key(&tkey(s, x, y))
    }

    /// The windows of the synthesis of `rect` (scale `s` up to the top) and the codeblocks they
    /// read.
    fn needs(&self, s: u32, rect: Rect) -> (Vec<Rect>, Vec<Need>) {
        // the window of each scale is the rectangle of samples it needs from the scale above
        let mut windows = Vec::with_capacity((self.max_scale - s + 1) as usize);
        let mut r = rect;
        for _ in s..=self.max_scale {
            r = r.window();
            windows.push(r);
        }
        let mut needs = Vec::new();
        for (k, w) in (s..).zip(&windows) {
            for (cx, cy, _) in w.cells(B as i64) {
                if self.exists(k, cx, cy) {
                    needs.push(Need::H(k, cx, cy));
                    if k == self.max_scale {
                        needs.push(Need::Ll(cx, cy));
                    }
                }
            }
        }
        (windows, needs)
    }

    /// `f` of the samples of scale `s` on `rect` (3 planes, Y, Co, Cg, of `rect.w() * rect.h()`),
    /// synthesized top down from [`Isyntax::inputs`] (no waits, no pool).
    fn samples<R>(
        &self,
        s: u32,
        rect: Rect,
        windows: &[Rect],
        blocks: &Blocks,
        f: impl FnOnce(&[i16]) -> R,
    ) -> R {
        // each step's samples are the LL of the next one
        PLANES.with_borrow_mut(|(ll, out)| {
            for k in (s..=self.max_scale).rev() {
                let i = (k - s) as usize;
                let to = if i == 0 { rect } else { windows[i - 1] };
                self.step(k, windows[i], to, ll, blocks, out);
                std::mem::swap(ll, out);
            }
            f(&ll[..3 * rect.w() * rect.h()])
        })
    }

    /// One synthesis step at scale `k`: the samples `to` from the coefficients `win` (LL: `ll`,
    /// the samples of scale `k + 1` on `win`, unless `k` is the top scale; H: the codeblocks).
    fn step(&self, k: u32, win: Rect, to: Rect, ll: &[i16], blocks: &Blocks, out: &mut Vec<i16>) {
        let top = k == self.max_scale;
        let (nx, ny) = (win.w(), win.h());
        let w2 = 2 * nx;
        let (ox, oy) = (dist(2 * win.x0, to.x0 - 1), dist(2 * win.y0, to.y0 - 1));
        let (tw, th) = (to.w(), to.h());
        if out.len() < 3 * tw * th {
            out.resize(3 * tw * th, 0);
        }
        let b = B as i64;
        SCRATCH.with_borrow_mut(|(buf, res, tmp)| {
            buf.resize(w2 * 2 * ny, 0);
            res.resize(w2 * 2 * ny, 0);
            tmp.resize(w2, 0);
            for c in 0..3 {
                if !top {
                    // LL: the samples of the scale above, as computed
                    for r in 0..ny {
                        buf[r * w2..r * w2 + nx]
                            .copy_from_slice(&ll[c * nx * ny + r * nx..c * nx * ny + (r + 1) * nx]);
                    }
                }
                for (cx, cy, part) in win.cells(b) {
                    let exists = self.exists(k, cx, cy);
                    let (px, py) = (dist(win.x0, part.x0), dist(win.y0, part.y0));
                    let (sx, sy) = (dist(cx * b, part.x0), dist(cy * b, part.y0));
                    let pw = part.w();
                    // LL from the file at the top; (255, 0, 0) without a tile or a parent
                    let ll_block = match exists {
                        true if top => Some(&blocks[&Need::Ll(cx, cy)]),
                        _ => None,
                    };
                    let dummy = !exists || (!top && !self.exists(k + 1, cx / 2, cy / 2));
                    if top || dummy {
                        for r in 0..part.h() {
                            let d = (py + r) * w2 + px;
                            let dst = &mut buf[d..d + pw];
                            match ll_block {
                                Some(t) => {
                                    let o = c * B * B + (sy + r) * B + sx;
                                    dst.copy_from_slice(&coeffs(t)[o..o + pw]);
                                }
                                None => dst.fill(DUMMY_LL[c]),
                            }
                        }
                    }
                    // H bands: HL right of LL, LH below, HH below right
                    let h = exists.then(|| &blocks[&Need::H(k, cx, cy)]);
                    for (sub, (qr, qc)) in [(0, nx), (ny, 0), (ny, nx)].into_iter().enumerate() {
                        for r in 0..part.h() {
                            let d = (qr + py + r) * w2 + qc + px;
                            let dst = &mut buf[d..d + pw];
                            match h {
                                Some(t) => {
                                    let o = c * 3 * B * B + sub * B * B + (sy + r) * B + sx;
                                    dst.copy_from_slice(&coeffs(t)[o..o + pw]);
                                }
                                None => dst.fill(0),
                            }
                        }
                    }
                }
                idwt_2d(buf, res, w2, tmp);
                let plane = &mut out[c * tw * th..(c + 1) * tw * th];
                for r in 0..th {
                    let o = (oy + r) * w2 + ox;
                    plane[r * tw..(r + 1) * tw].copy_from_slice(&res[o..o + tw]);
                }
            }
        });
    }
}

/// The decoder of one cached unit of coefficients: the codeblocks of the three colours of a tile,
/// H bands or top-scale LL. `mask` says which colours have a codeblock; the parts are theirs, in
/// colour order. One decoder per (band, mask) sits in every level's codec list.
pub(super) struct HulskenUnit {
    version: u32,
    ll: bool,
    mask: u8,
}

/// The index of the decoder of a unit in a level's codec list.
fn codec_index(ll: bool, mask: u8) -> u8 {
    u8::from(ll) << 3 | mask
}

/// The codec list of every level, in `codec_index` order.
pub(super) fn codecs(version: u32) -> SmallVec<[Codec; 1]> {
    (0..16u8)
        .map(|i| {
            Codec::Custom(Arc::new(HulskenUnit {
                version,
                ll: i >> 3 == 1,
                mask: i & 7,
            }))
        })
        .collect()
}

/// The coefficients of a decoded unit.
fn coeffs(c: &Chunk) -> &[i16] {
    match c {
        Chunk::Coeffs(c) => c,
        _ => &[],
    }
}

impl ChunkDecoder for HulskenUnit {
    fn ability(&self) -> Ability {
        Ability {
            // every unit is worth a hand-off: a read needs dozens of them, and the codeblocks a
            // read missed decode over the idle cores
            heavy_pixels: 1,
            // the coefficients of up to three subbands of three channels, 16 bits each
            held_per_pixel: 6,
            ..Ability::whole(CodecName::Hulsken)
        }
    }

    /// A unit holds the coefficients of a 128 x 128 cell; nothing in its codeblocks says more.
    fn probe(&self, _parts: &[Bytes]) -> Result<FrameInfo> {
        Ok(FrameInfo {
            size: Size {
                w: B as u32,
                h: B as u32,
            },
            layout: SampleLayout::GRAY16,
        })
    }

    fn decode(&self, parts: &[Bytes], _req: &DecodeReq, _cx: &DecodeCx<'_>) -> Result<Chunk> {
        let present = self.mask.count_ones() as usize;
        if parts.len() != present {
            bail!(
                Other,
                "iSyntax: {} codeblocks for a tile that has {present}",
                parts.len()
            );
        }
        let mut parts = parts.iter();
        // the colours' planes appended in turn
        let (n, coefficient) = if self.ll { (B * B, 0) } else { (3 * B * B, 1) };
        let mut out = Vec::with_capacity(3 * n);
        for (c, dummy) in DUMMY_LL.into_iter().enumerate() {
            match (self.mask >> c & 1 == 1).then(|| parts.next()).flatten() {
                Some(data) => {
                    hulsken::decode(data, B, B, coefficient, self.version, &mut out, n)?;
                }
                // a colour without a codeblock: LL (255, 0, 0), H 0
                None => out.resize(out.len() + n, if self.ll { dummy } else { 0 }),
            }
        }
        if out.len() != 3 * n {
            bail!(
                Other,
                "iSyntax: a tile decoded to {} coefficients",
                out.len()
            );
        }
        Ok(Chunk::Coeffs(out.into_boxed_slice()))
    }
}

/// One level of an iSyntax slide as a synthesizer: a read is cut into chunks, each chunk is
/// one region in the cache, made from the codeblocks its window chain reads at every scale.
pub(super) struct IsyntaxLevel {
    pub(super) header: Arc<Header>,
    /// The level, which is also the scale of its samples.
    pub(super) s: u32,
    pub(super) blob: BlobId,
    /// The largest codeblock read: [`MAX_CODEBLOCK`] within the slide's `tile_bytes`.
    pub(super) max_codeblock: u64,
}

impl IsyntaxLevel {
    /// API pixel to tile-grid pixel offset of the level.
    fn off(&self) -> i64 {
        self.header.offsets[self.s as usize]
    }

    /// A rectangle of level pixels in tile-grid coordinates.
    fn grid_rect(&self, r: Px) -> Rect {
        let (x0, y0) = (r.x + self.off(), r.y + self.off());
        Rect {
            x0,
            y0,
            x1: x0 + i64::from(r.w),
            y1: y0 + i64::from(r.h),
        }
    }

    /// A rectangle of the tile grid in level pixels. Its sides are at most a chunk's.
    fn level_rect(&self, r: Rect) -> Px {
        Px {
            x: r.x0 - self.off(),
            y: r.y0 - self.off(),
            w: r.w() as u32,
            h: r.h() as u32,
        }
    }

    /// Where the codeblocks of a unit are, and how it is cached.
    fn stored(&self, n: Need) -> Result<Input> {
        let h = &self.header;
        let (k, x, y, ll) = match n {
            Need::H(k, x, y) => (k, x, y, false),
            Need::Ll(x, y) => (h.max_scale, x, y, true),
        };
        let t = h.tiles.get(&tkey(k, x, y)).copied().unwrap_or_default();
        let max_cb = self.max_codeblock;
        let mut ranges = SmallVec::new();
        let mut mask = 0u8;
        for (c, cb) in if ll { t.ll } else { t.h }.into_iter().enumerate() {
            let Some(cb) = cb else { continue };
            if u64::from(cb.size) > max_cb {
                bail!(Other, "iSyntax: codeblock of {} bytes", cb.size);
            }
            // offsets from the file: one near u64::MAX is past its end, refused by the fetch
            ranges.push(cb.offset..cb.offset.saturating_add(u64::from(cb.size)));
            mask |= 1 << c;
        }
        // the cell's place in the grid of its scale: it exists, so x and y are within the grid
        let (gw, _) = h.grid(k);
        let cell = y as u64 * gw as u64 + x as u64;
        // under its own scale: the reads of every level share one decoded copy
        Ok(Input::Stored {
            level: k as u16,
            kind: ChunkKind::Coeffs {
                band: if ll { BAND_LL } else { BAND_H },
            },
            index: cell,
            loc: Loc {
                blob: self.blob,
                ranges,
                codec: codec_index(ll, mask).into(),
                size: Size {
                    w: B as u32,
                    h: B as u32,
                },
            },
        })
    }
}

impl Synthesize for IsyntaxLevel {
    /// The level's valid range of the read, in chunks of at most `CHUNK_LEN` samples a side
    /// from the read's origin; the chunks that overlap no tile are left to the background.
    fn pieces(&self, rect: Px, out: &mut Vec<Px>) {
        let h = &self.header;
        let off = self.off();
        let (lw, lh) = h.dims[self.s as usize];
        // only the level's valid range is painted
        let x0 = rect.x.max(0);
        let y0 = rect.y.max(0);
        let x1 = rect.x.saturating_add(i64::from(rect.w)).min(lw as i64);
        let y1 = rect.y.saturating_add(i64::from(rect.h)).min(lh as i64);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let ts = T as i64;
        // the samples to synthesize (tile-grid coordinates), in chunks that overlap a tile
        for cy in (y0 + off..y1 + off).step_by(CHUNK_LEN) {
            for cx in (x0 + off..x1 + off).step_by(CHUNK_LEN) {
                let r = Rect {
                    x0: cx,
                    y0: cy,
                    x1: (cx + CHUNK).min(x1 + off),
                    y1: (cy + CHUNK).min(y1 + off),
                };
                let present = || r.cells(ts).filter(|&(tx, ty, _)| h.exists(self.s, tx, ty));
                if present().count() < r.cells(ts).count() {
                    // a chunk with an absent tile: one piece per existing tile
                    out.extend(present().map(|(_, _, part)| self.level_rect(part)));
                } else if present().next().is_some() {
                    out.push(self.level_rect(r));
                }
            }
        }
    }

    fn key(&self, _piece: Px) -> DerivedKey {
        DerivedKey::Region
    }

    /// Every codeblock the window chain of the piece reads, at every scale.
    fn inputs(&self, piece: Px, _t: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        let (_, needs) = self.header.needs(self.s, self.grid_rect(piece));
        needs
            .into_iter()
            .map(|n| self.stored(n))
            .collect::<Result<Vec<_>>>()
            .map_err(PlanError::Fail)
    }

    /// RGB pixels of the piece (rows of its width), synthesized top down from the codeblocks.
    fn compose(&self, piece: Px, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        let h = &self.header;
        let (s, rect) = (self.s, self.grid_rect(piece));
        let (windows, needs) = h.needs(s, rect);
        if needs.len() != got.len() {
            bail!(
                Other,
                "iSyntax: {} decoded codeblocks for a region that reads {}",
                got.len(),
                needs.len()
            );
        }
        // the synthesis indexes the coefficients: each unit must hold all of its planes
        for (n, chunk) in needs.iter().zip(got) {
            let want = match n {
                Need::H(..) => 9 * B * B,
                Need::Ll(..) => 3 * B * B,
            };
            if coeffs(chunk).len() != want {
                bail!(
                    Other,
                    "iSyntax: a decoded tile has {} coefficients, not {want}",
                    coeffs(chunk).len()
                );
            }
        }
        let blocks: Blocks = needs.into_iter().zip(got.iter().cloned()).collect();
        Ok(h.samples(s, rect, &windows, &blocks, |p| {
            let n = rect.w() * rect.h();
            let mut rgb = cx.bufs.empty::<u8>(n * 3);
            let (y, rest) = p.split_at(n);
            let (co, cg) = rest.split_at(n);
            append_with(&mut rgb, n * 3, 3, |at, o| {
                let i = at / 3;
                let (y, co, cg) = (&y[i..], &co[i..], &cg[i..]);
                for (((px, &y), &co), &cg) in
                    o.as_chunks_mut::<3>().0.iter_mut().zip(y).zip(co).zip(cg)
                {
                    let yv = if y == i16::MIN { 0 } else { i32::from(y).abs() };
                    let (co, cg) = (i32::from(co), i32::from(cg));
                    let tmp = yv - (cg >> 1);
                    let g = tmp + cg;
                    let b = tmp - (co >> 1);
                    let r = b + co;
                    px[0] = r.clamp(0, 255) as u8;
                    px[1] = g.clamp(0, 255) as u8;
                    px[2] = b.clamp(0, 255) as u8;
                }
            });
            Chunk::U8 {
                size: Size {
                    w: rect.w() as u32,
                    h: rect.h() as u32,
                },
                layout: SampleLayout::RGB8,
                data: rgb,
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{
        super::codeblocks::{div_trunc, first_valid_coef, tkey},
        *,
    };

    #[test]
    fn a_window_holds_the_coefficients_of_its_samples() {
        // a whole tile: samples 256x.. (interleaved positions 256x - 1 ..)
        let t = Rect {
            x0: 512,
            y0: 0,
            x1: 768,
            y1: 256,
        };
        let w = t.window();
        assert_eq!((w.x0, w.x1), (255 - MARGIN, 385 + MARGIN));
        // positions inside the window, clear of its first and last two
        let (first, last) = (t.x0 - 1 - 2 * w.x0, t.x1 - 2 - 2 * w.x0);
        assert!(first >= 1 && last <= 2 * (w.x1 - w.x0) - 3);
    }

    #[test]
    fn cells_cover_a_rect() {
        let r = Rect {
            x0: -3,
            y0: 120,
            x1: 130,
            y1: 300,
        };
        let cells: Vec<_> = r.cells(128).collect();
        assert_eq!(cells.len(), 3 * 3);
        assert_eq!(
            cells.iter().map(|c| c.2.w() * c.2.h()).sum::<usize>(),
            r.w() * r.h()
        );
    }

    fn rect(x0: i64, y0: i64, x1: i64, y1: i64) -> Rect {
        Rect { x0, y0, x1, y1 }
    }

    #[rstest]
    #[case::inside(rect(0, 0, 10, 10), rect(2, 3, 4, 5), Some(rect(2, 3, 4, 5)))]
    #[case::overlap(rect(0, 0, 10, 10), rect(5, -5, 15, 5), Some(rect(5, 0, 10, 5)))]
    #[case::one_sample(rect(0, 0, 10, 10), rect(9, 9, 20, 20), Some(rect(9, 9, 10, 10)))]
    #[case::touching_right(rect(0, 0, 10, 10), rect(10, 0, 20, 10), None)]
    #[case::touching_below(rect(0, 0, 10, 10), rect(0, 10, 10, 20), None)]
    #[case::disjoint(rect(0, 0, 10, 10), rect(-20, -20, -10, -10), None)]
    #[case::empty(rect(0, 0, 10, 10), rect(5, 5, 5, 6), None)]
    #[case::limits(rect(i64::MIN, i64::MIN, i64::MAX, i64::MAX), rect(-1, -1, 1, 1), Some(rect(-1, -1, 1, 1)))]
    fn intersections(#[case] a: Rect, #[case] b: Rect, #[case] want: Option<Rect>) {
        assert_eq!(a.intersect(&b), want);
        assert_eq!(b.intersect(&a), want);
    }

    /// Windows round towards minus infinity (negative coordinates of the padding included).
    #[rstest]
    #[case::origin(rect(0, 0, 1, 1), rect(-1 - MARGIN, -1 - MARGIN, 1 + MARGIN, 1 + MARGIN))]
    #[case::odd(rect(3, 5, 7, 9), rect(-MARGIN, 1 - MARGIN, 4 + MARGIN, 5 + MARGIN))]
    #[case::negative(rect(-5, -4, -1, 0), rect(-4 - MARGIN, -3 - MARGIN, MARGIN, 1 + MARGIN))]
    #[case::one_tile(rect(0, 0, 256, 256), rect(-1 - MARGIN, -1 - MARGIN, 129 + MARGIN, 129 + MARGIN))]
    fn windows(#[case] r: Rect, #[case] want: Rect) {
        assert_eq!(r.window(), want);
    }

    #[rstest]
    #[case::one_cell(rect(0, 0, 128, 128), &[(0, 0, rect(0, 0, 128, 128))])]
    #[case::one_sample_past(rect(0, 0, 129, 1), &[(0, 0, rect(0, 0, 128, 1)), (1, 0, rect(128, 0, 129, 1))])]
    #[case::negative(rect(-1, -128, 0, -127), &[(-1, -1, rect(-1, -128, 0, -127))])]
    #[case::last_sample(rect(255, 255, 256, 256), &[(1, 1, rect(255, 255, 256, 256))])]
    fn cells(#[case] r: Rect, #[case] want: &[(i64, i64, Rect)]) {
        assert_eq!(r.cells(128).collect::<Vec<_>>(), want);
        assert_eq!(
            (r.w(), r.h()),
            ((r.x1 - r.x0) as usize, (r.y1 - r.y0) as usize)
        );
    }

    /// Keys of the tile map: scale in the top byte, y in 24 bits, x in 28.
    #[rstest]
    #[case::origin(0, 0, 0, 0)]
    #[case::scale(3, 1, 2, 3 << 56 | 2 << 28 | 1)]
    #[case::largest(15, (1 << 28) - 1, (1 << 24) - 1, 15 << 56 | ((1 << 24) - 1) << 28 | ((1 << 28) - 1))]
    // past the fields: masked (the header keeps blocks within the grid, below 2^23)
    #[case::x_past_28_bits(0, 1 << 28, 0, 0)]
    #[case::y_past_24_bits(0, 0, 1 << 24, 0)]
    #[case::negative_x(0, -1, 0, (1 << 28) - 1)]
    fn tile_keys(#[case] s: u32, #[case] x: i64, #[case] y: i64, #[case] want: u64) {
        assert_eq!(tkey(s, x, y), want);
    }

    #[rstest]
    #[case(0, 1)]
    #[case(1, 4)]
    #[case(2, 10)]
    #[case(15, (3 << 15) - 2)]
    fn first_valid_coefficients(#[case] s: u32, #[case] want: i64) {
        assert_eq!(first_valid_coef(s), want);
    }

    #[rstest]
    #[case(7, 2, 3)]
    #[case(-7, 2, -3)]
    #[case(0, 5, 0)]
    #[case(i64::MIN, 1, i64::MIN)]
    fn divisions_truncate(#[case] a: i64, #[case] b: i64, #[case] want: i64) {
        assert_eq!(div_trunc(a, b), want);
    }

    use crate::core::{
        buf::BufPool,
        chunk::SlideId,
        error::ChunkAt,
        io::{Blob, MemBlob},
        limits::Limits,
        plan::MetaCache,
        task::block_on,
    };

    use super::super::testutil::tiny;

    /// Decodes `parts` as a unit of `mask` (H bands, or a top LL).
    fn unit(ll: bool, mask: u8, parts: &[&[u8]]) -> Result<Vec<i16>> {
        let parts: Vec<Bytes> = parts.iter().map(|p| Bytes::copy_from_slice(p)).collect();
        let bufs = BufPool::new(0);
        let limits = Limits::DEFAULT;
        let cx = DecodeCx {
            bufs: &bufs,
            limits: &limits,
        };
        let req = DecodeReq {
            region: None,
            reduce: 0,
            expect: Size {
                w: B as u32,
                h: B as u32,
            },
            at: ChunkAt {
                image: 0,
                level: 0,
                index: 0,
            },
        };
        let u = HulskenUnit {
            version: 1,
            ll,
            mask,
        };
        u.decode(&parts, &req, &cx).map(|c| coeffs(&c).to_vec())
    }

    /// Every unit decoder names its codec Hulsken: a decode error says so.
    #[test]
    fn units_are_named_hulsken() {
        for c in codecs(1) {
            let Codec::Custom(d) = c else {
                panic!("a unit decoder");
            };
            assert_eq!(d.ability().name, CodecName::Hulsken);
        }
    }

    /// A unit takes one codeblock for each colour of its mask, no more, no fewer.
    #[rstest]
    #[case::h_all(false, 0b111, 3, Ok(()))]
    #[case::h_two_of_three(false, 0b111, 2, Err("iSyntax: 2 codeblocks for a tile that has 3"))]
    #[case::h_four_of_three(false, 0b111, 4, Err("iSyntax: 4 codeblocks for a tile that has 3"))]
    #[case::h_none_of_one(false, 0b010, 0, Err("iSyntax: 0 codeblocks for a tile that has 1"))]
    #[case::ll_two(true, 0b110, 2, Ok(()))]
    #[case::ll_three_of_two(true, 0b110, 3, Err("iSyntax: 3 codeblocks for a tile that has 2"))]
    #[case::empty_mask(false, 0, 0, Ok(()))]
    #[case::empty_mask_one_part(true, 0, 1, Err("iSyntax: 1 codeblocks for a tile that has 0"))]
    fn units_take_a_codeblock_per_colour(
        #[case] ll: bool,
        #[case] mask: u8,
        #[case] n: usize,
        #[case] want: std::result::Result<(), &str>,
    ) {
        let parts = vec![&[0u8; 8][..]; n];
        let got = unit(ll, mask, &parts);
        match want {
            Ok(()) => {
                let planes = if ll { 1 } else { 3 };
                assert_eq!(got.unwrap().len(), 3 * planes * B * B);
            }
            Err(msg) => assert_eq!(got.unwrap_err().to_string(), format!("corrupt file: {msg}")),
        }
    }

    /// Colours without a codeblock: LL (255, 0, 0), H 0; codeblocks of 8 bytes decode to zeros.
    #[rstest]
    #[case::ll_all(true, 0b111, [0, 0, 0])]
    #[case::ll_no_y(true, 0b110, [255, 0, 0])]
    #[case::ll_only_y(true, 0b001, [0, 0, 0])]
    #[case::ll_none(true, 0, [255, 0, 0])]
    #[case::h_none(false, 0, [0, 0, 0])]
    #[case::h_only_cg(false, 0b100, [0, 0, 0])]
    fn missing_colours_of_a_unit(#[case] ll: bool, #[case] mask: u8, #[case] want: [i16; 3]) {
        let parts = vec![&[1u8; 8][..]; mask.count_ones() as usize];
        let got = unit(ll, mask, &parts).unwrap();
        let n = got.len() / 3;
        for (c, plane) in got.chunks(n).enumerate() {
            assert!(plane.iter().all(|&v| v == want[c]), "colour {c}");
        }
    }

    /// The level `s` of [`tiny`], its codeblocks limited to `max_codeblock` bytes.
    fn tiny_level(s: u32, max_codeblock: u64) -> IsyntaxLevel {
        let header = block_on(super::super::header::parse(&MemBlob::new(tiny().bytes()))).unwrap();
        IsyntaxLevel {
            header: Arc::new(header),
            s,
            blob: BlobId(0),
            max_codeblock,
        }
    }

    fn inputs_of(l: &IsyntaxLevel, piece: Px) -> std::result::Result<Vec<Input>, PlanError> {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(MemBlob::new(Vec::new()))];
        let cache = MetaCache::new(1 << 20);
        let limits = Limits::DEFAULT;
        let t = Tables::new(&blobs, &cache, SlideId(1), &limits);
        l.inputs(piece, &t)
    }

    /// The inputs of a piece: every codeblock unit of its window chain, under the level of its
    /// own scale, with the decoder of its colour mask; units over the codeblock limit refused.
    #[test]
    fn inputs_of_a_piece() {
        // grid x 1020..1030: coefficients 508..517 at scale 0, 252..260 at scale 1
        let piece = Px {
            x: 1011,
            y: 100,
            w: 10,
            h: 8,
        };
        let l = tiny_level(0, MAX_CODEBLOCK);
        let inputs = inputs_of(&l, piece).unwrap();
        let mut seen = Vec::new();
        for i in &inputs {
            let Input::Stored {
                level, kind, loc, ..
            } = i
            else {
                panic!("stored");
            };
            let ChunkKind::Coeffs { band } = kind else {
                panic!("coefficients");
            };
            assert!(loc.ranges.iter().all(|r| r.end - r.start == 8));
            seen.push((
                *level,
                *band,
                u8::try_from(loc.codec).unwrap(),
                loc.ranges.len(),
            ));
        }
        // scale 0: H of tiles 3 and 4 (the piece straddles grid x 1024); scale 1: H and LL of
        // tiles 1 and 2, whose LL lacks colour 0
        seen.sort_unstable();
        assert_eq!(
            seen,
            [
                (0, BAND_H, codec_index(false, 0b111), 3),
                (0, BAND_H, codec_index(false, 0b111), 3),
                (1, BAND_H, codec_index(false, 0b111), 3),
                (1, BAND_H, codec_index(false, 0b111), 3),
                (1, BAND_LL, codec_index(true, 0b110), 2),
                (1, BAND_LL, codec_index(true, 0b111), 3),
            ]
        );
        for (max, ok) in [(7, false), (8, true)] {
            match inputs_of(&tiny_level(0, max), piece) {
                Ok(v) => assert!(ok && v.len() == inputs.len()),
                Err(PlanError::Fail(e)) => {
                    assert!(!ok);
                    assert_eq!(e.to_string(), "corrupt file: iSyntax: codeblock of 8 bytes");
                }
                Err(e) => panic!("{e:?}"),
            }
        }
    }

    /// `compose` checks what it was given against what the piece reads: the count of units and
    /// the coefficients of each.
    #[test]
    fn compose_checks_its_units() {
        let l = tiny_level(1, MAX_CODEBLOCK);
        let piece = Px {
            x: 500,
            y: 40,
            w: 20,
            h: 10,
        };
        let inputs = inputs_of(&l, piece).unwrap();
        let unit_of = |i: &Input| {
            let Input::Stored { kind, .. } = i else {
                panic!("stored");
            };
            let n = match kind {
                ChunkKind::Coeffs { band: BAND_LL } => 3 * B * B,
                _ => 9 * B * B,
            };
            Arc::new(Chunk::Coeffs(vec![0i16; n].into()))
        };
        let got: Vec<Arc<Chunk>> = inputs.iter().map(unit_of).collect();
        let bufs = BufPool::new(0);
        let limits = Limits::DEFAULT;
        let cx = DecodeCx {
            bufs: &bufs,
            limits: &limits,
        };
        let ok = l.compose(piece, &got, &cx).unwrap();
        let Chunk::U8 { size, data, .. } = &ok else {
            panic!("pixels");
        };
        assert_eq!((size.w, size.h), (20, 10));
        // all zeros: black
        assert!(data.iter().all(|&v| v == 0));
        // one unit fewer, one more
        let Err(e) = l.compose(piece, &got[1..], &cx) else {
            panic!("composed");
        };
        assert_eq!(
            e.to_string(),
            format!(
                "corrupt file: iSyntax: {} decoded codeblocks for a region that reads {}",
                got.len() - 1,
                got.len()
            )
        );
        let mut more = got.clone();
        more.push(Arc::clone(&got[0]));
        assert!(l.compose(piece, &more, &cx).is_err());
        // a unit short of a plane, or of one coefficient, or longer
        for delta in [-(B as i64 * B as i64), -1, 1] {
            let mut bad = got.clone();
            let n = coeffs(&bad[0]).len();
            let len = (n as i64 + delta) as usize;
            bad[0] = Arc::new(Chunk::Coeffs(vec![0i16; len].into()));
            let Err(e) = l.compose(piece, &bad, &cx) else {
                panic!("composed");
            };
            assert_eq!(
                e.to_string(),
                format!("corrupt file: iSyntax: a decoded tile has {len} coefficients, not {n}")
            );
        }
        // a unit that is not coefficients
        let mut bad = got.clone();
        bad[0] = Arc::new(Chunk::Absent);
        assert!(l.compose(piece, &bad, &cx).is_err());
    }
}
