//! The code-block layout of a JPEG 2000 codestream, from its headers (SIZ, and COD and COC in
//! the main and tile-part headers): the code-block sizes, which must be those of the standard,
//! and what the pure-Rust decoder's tag trees cost to build before it reads a packet.
//!
//! dicom-toolkit-jpeg2000 builds two tag trees per precinct and sub-band, over the precinct's
//! grid of `gx` x `gy` code-blocks, and builds every node of a full quadtree of
//! `L = ceil(log2(max(gx, gy)))` levels, those of no area included: `(4^(L+1) - 1) / 3` nodes,
//! `max(gx, gy)²` rather than `gx * gy`. A thin image (1 x 11877 pixels) costs seconds in a
//! few dozen bytes of header. The headers are read here as that decoder reads them (COD and
//! COC field by field, whatever their length says; a tile-part's COD replacing every
//! component's style, its COC one), more permissively where it fails: the cost is an upper
//! bound of what it builds whenever it decodes.

use std::collections::BTreeMap;

use super::codestream::codestream;

/// Most decomposition levels (ISO/IEC 15444-1, A.6.1; the decoders' limit too).
const MAX_LEVELS: u8 = 32;

/// A component's coding style (COD or COC): what sizes its code-blocks and precincts.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Style {
    pub(super) levels: u8,
    /// Code-block width and height exponents (xcb, ycb: 2^xcb x 2^ycb samples).
    pub(super) xcb: u8,
    pub(super) ycb: u8,
    /// Precinct exponents (PPx, PPy) of each resolution, 0 to `levels`.
    precincts: Vec<(u8, u8)>,
}

impl Style {
    /// Whether the code-block size is the standard's: 4 to 1024 samples a side, at most 4096
    /// samples (ISO/IEC 15444-1, A.6.1: xcb, ycb <= 10, xcb + ycb <= 12).
    pub(super) fn in_spec(&self) -> bool {
        self.xcb <= 10 && self.ycb <= 10 && self.xcb + self.ycb <= 12
    }
}

/// A component of the SIZ marker: its subsampling.
#[derive(Clone, Copy)]
struct Component {
    dx: u64,
    dy: u64,
}

/// The image and tile grid of the SIZ marker.
struct Siz {
    /// Xsiz, Ysiz, XOsiz, YOsiz.
    x1: u64,
    y1: u64,
    x0: u64,
    y0: u64,
    /// XTsiz, YTsiz, XTOsiz, YTOsiz.
    tw: u64,
    th: u64,
    tx0: u64,
    ty0: u64,
    components: Vec<Component>,
}

/// The headers of a codestream: the image, and the coding style of each component of each
/// tile.
pub(super) struct Layout {
    siz: Siz,
    /// The main header's style of each component.
    main: Vec<Style>,
    /// Tiles whose tile-part headers changed a style: each component's style.
    tiles: BTreeMap<u64, Vec<Style>>,
}

/// Bytes of a codestream, read in order.
struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn bytes<const N: usize>(&mut self) -> Option<[u8; N]> {
        let v = self.b.get(self.pos..self.pos.checked_add(N)?)?;
        self.pos += N;
        v.try_into().ok()
    }

    fn u8(&mut self) -> Option<u8> {
        self.bytes::<1>().map(|[b]| b)
    }

    fn u16(&mut self) -> Option<u16> {
        self.bytes().map(u16::from_be_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.bytes().map(u32::from_be_bytes)
    }

    /// The marker at the current position, without moving.
    fn peek_marker(&self) -> Option<u8> {
        match self.b.get(self.pos..self.pos.checked_add(2)?)? {
            [0xff, m] => Some(*m),
            _ => None,
        }
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        let to = self.pos.checked_add(n)?;
        (to <= self.b.len()).then(|| self.pos = to)
    }

    /// Skips a marker segment's length and contents.
    fn skip_segment(&mut self) -> Option<()> {
        let len = usize::from(self.u16()?.checked_sub(2)?);
        self.skip(len)
    }
}

/// SPcod or SPcoc, field by field; `precincts`: Scod or Scoc says they are given.
fn style(r: &mut Reader, precincts: bool) -> Option<Style> {
    let levels = r.u8()?;
    if levels > MAX_LEVELS {
        return None;
    }
    let xcb = r.u8()?.checked_add(2)?;
    let ycb = r.u8()?.checked_add(2)?;
    // code-block style, wavelet transform
    r.skip(2)?;
    let precincts = (0..=levels)
        .map(|_| {
            if precincts {
                r.u8().map(|p| (p & 15, p >> 4))
            } else {
                Some((15, 15))
            }
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Style {
        levels,
        xcb,
        ycb,
        precincts,
    })
}

/// A COD marker segment (after the marker): the style of every component.
fn cod(r: &mut Reader) -> Option<Style> {
    // Lcod, then Scod, progression order, layers (2), multiple component transform
    r.u16()?;
    let scod = r.u8()?;
    r.skip(4)?;
    style(r, scod & 1 != 0)
}

/// A COC marker segment (after the marker): one component's style.
fn coc(r: &mut Reader, components: usize) -> Option<(usize, Style)> {
    r.u16()?;
    let c = if components < 257 {
        usize::from(r.u8()?)
    } else {
        usize::from(r.u16()?)
    };
    let scoc = r.u8()?;
    Some((c, style(r, scoc & 1 != 0)?))
}

fn siz(r: &mut Reader) -> Option<Siz> {
    // Lsiz, Rsiz
    r.skip(4)?;
    let mut v = [0u64; 8];
    for x in &mut v {
        *x = u64::from(r.u32()?);
    }
    let [x1, y1, x0, y0, tw, th, tx0, ty0] = v;
    let n = r.u16()?;
    let components = (0..n)
        .map(|_| {
            let [_, dx, dy] = r.bytes::<3>()?;
            Some(Component {
                dx: u64::from(dx),
                dy: u64::from(dy),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    // B.3: the first tile holds the image's first sample (so no tile lies outside the image:
    // each one's area, `tile`, is not empty)
    let ok = x0 < x1 && y0 < y1 && tw > 0 && th > 0;
    let ok = ok && tx0 <= x0 && ty0 <= y0 && tx0 + tw > x0 && ty0 + th > y0;
    let ok = ok && !components.is_empty() && components.iter().all(|c| c.dx > 0 && c.dy > 0);
    ok.then_some(Siz {
        x1,
        y1,
        x0,
        y0,
        tw,
        th,
        tx0,
        ty0,
        components,
    })
}

impl Siz {
    fn tiles_across(&self) -> u64 {
        (self.x1 - self.tx0).div_ceil(self.tw)
    }

    fn tiles(&self) -> u64 {
        self.tiles_across()
            .saturating_mul((self.y1 - self.ty0).div_ceil(self.th))
    }

    /// Tile `t`'s area on the reference grid: x0, y0, x1, y1 (B-7 to B-10).
    fn tile(&self, t: u64) -> [u64; 4] {
        let (p, q) = (t % self.tiles_across(), t / self.tiles_across());
        [
            (self.tx0 + p * self.tw).max(self.x0),
            (self.ty0 + q * self.th).max(self.y0),
            (self.tx0 + (p + 1) * self.tw).min(self.x1),
            (self.ty0 + (q + 1) * self.th).min(self.y1),
        ]
    }
}

/// Reads the headers; `None` when they cannot be read (the decoder fails on them too).
pub(super) fn read(data: &[u8]) -> Option<Layout> {
    let mut r = Reader {
        b: codestream(data)?,
        pos: 2,
    };
    if r.peek_marker()? != 0x51 {
        return None;
    }
    r.skip(2)?;
    let siz = siz(&mut r)?;
    let n = siz.components.len();
    let (mut main_cod, mut main_coc) = (None, vec![None; n]);
    // the main header, up to the first tile-part
    loop {
        let m = r.peek_marker()?;
        if m == 0x90 {
            break;
        }
        r.skip(2)?;
        match m {
            0x52 => main_cod = Some(cod(&mut r)?),
            0x53 => {
                let (c, s) = coc(&mut r, n)?;
                *main_coc.get_mut(c)? = Some(s);
            }
            0x30..=0x3f => {}
            _ => r.skip_segment()?,
        }
    }
    let main_cod = main_cod?;
    let main: Vec<Style> = main_coc
        .into_iter()
        .map(|s| s.unwrap_or_else(|| main_cod.clone()))
        .collect();
    // tile-parts: SOT, header markers up to SOD, data; the next one after Psot bytes
    let mut tiles: BTreeMap<u64, Vec<Style>> = BTreeMap::new();
    let count = siz.tiles();
    while r.peek_marker() == Some(0x90) {
        let sot = r.pos;
        r.skip(2)?;
        // Lsot, Isot, Psot, TPsot, TNsot
        r.u16()?;
        let t = u64::from(r.u16()?);
        let psot = r.u32()? as usize;
        r.skip(2)?;
        if t >= count {
            return None;
        }
        loop {
            let Some(m) = r.peek_marker() else {
                // the decoder stops reading tile-parts here
                return Some(Layout { siz, main, tiles });
            };
            r.skip(2)?;
            match m {
                0x93 | 0xd9 => break,
                0x52 | 0x53 => {
                    let styles = tiles.entry(t).or_insert_with(|| main.clone());
                    if m == 0x52 {
                        let s = cod(&mut r)?;
                        styles.fill(s);
                    } else {
                        let (c, s) = coc(&mut r, n)?;
                        *styles.get_mut(c)? = s;
                    }
                }
                0x30..=0x3f => {}
                _ => r.skip_segment()?,
            }
        }
        // the tile-part's data: Psot counts from its SOT marker (0: up to the end)
        let data = if psot == 0 {
            r.b.len() - r.pos
        } else {
            let header = r.pos - sot;
            match psot.checked_sub(header) {
                Some(n) => n,
                // the decoder reads no data, and goes on after the header
                None => continue,
            }
        };
        r.skip(data)?;
    }
    Some(Layout { siz, main, tiles })
}

impl Layout {
    /// Every style of the codestream, main and tile-part headers.
    pub(super) fn styles(&self) -> impl Iterator<Item = &Style> {
        self.main.iter().chain(self.tiles.values().flatten())
    }

    /// The tag tree nodes the pure-Rust decoder builds (at most), and the samples of every
    /// component of every tile.
    pub(super) fn tag_tree_nodes(&self) -> (u64, u64) {
        let (mut nodes, mut samples) = (0u64, 0u64);
        // `check` refused more tiles before
        if self.siz.tiles() > super::codestream::MAX_TILES {
            return (u64::MAX, 0);
        }
        for t in 0..self.siz.tiles() {
            let styles = self.tiles.get(&t).unwrap_or(&self.main);
            let [x0, y0, x1, y1] = self.siz.tile(t);
            for (c, s) in self.siz.components.iter().zip(styles) {
                // the tile-component (B-12)
                let rect = [
                    x0.div_ceil(c.dx),
                    y0.div_ceil(c.dy),
                    x1.div_ceil(c.dx),
                    y1.div_ceil(c.dy),
                ];
                samples =
                    samples.saturating_add((rect[2] - rect[0]).saturating_mul(rect[3] - rect[1]));
                nodes = nodes.saturating_add(component_nodes(rect, s));
            }
        }
        (nodes, samples)
    }
}

/// Tag tree nodes of one tile-component `rect` (x0, y0, x1, y1) of style `s`, as
/// dicom-toolkit-jpeg2000 lays its resolutions, sub-bands and precincts out (B-14 to B-18).
fn component_nodes(rect: [u64; 4], s: &Style) -> u64 {
    let nl = u32::from(s.levels);
    let mut nodes = 0u64;
    for r in 0..=nl {
        let (ppx, ppy) = s.precincts[r as usize];
        let (ppx, ppy) = (u32::from(ppx), u32::from(ppy));
        // precincts of this resolution (B-16), on its own grid
        let res = rect.map(|v| v.div_ceil(1 << (nl - r)));
        let count = |a: u64, b: u64, e: u32| {
            if a == b {
                0
            } else {
                b.div_ceil(1 << e) - a / (1 << e)
            }
        };
        let precincts = count(res[0], res[2], ppx).saturating_mul(count(res[1], res[3], ppy));
        // in the sub-bands: half the size past resolution 0 (the decoder refuses 0 there)
        let (px, py) = if r == 0 {
            (ppx, ppy)
        } else if ppx == 0 || ppy == 0 {
            continue;
        } else {
            (ppx - 1, ppy - 1)
        };
        // code-blocks, at most a precinct (B-17, B-18)
        let (cx, cy) = (u32::from(s.xcb).min(px), u32::from(s.ycb).min(py));
        let (level, bands): (u32, &[(u64, u64)]) = if r == 0 {
            (nl, &[(0, 0)])
        } else {
            (nl - (r - 1), &[(1, 0), (0, 1), (1, 1)])
        };
        for &(xo, yo) in bands {
            // the sub-band (B-15)
            let band = |v: u64, o: u64| {
                let shift = if level > 0 { o << (level - 1) } else { 0 };
                v.saturating_sub(shift).div_ceil(1 << level)
            };
            let b = [
                band(rect[0], xo),
                band(rect[1], yo),
                band(rect[2], xo),
                band(rect[3], yo),
            ];
            // code-blocks of a precinct: those of the whole sub-band, at most a precinct's
            let blocks = |a: u64, b: u64, e: u32, p: u32| {
                if a == b {
                    0
                } else {
                    (b.div_ceil(1 << e) - a / (1 << e)).min(1 << (p - e))
                }
            };
            let gx = blocks(b[0], b[2], cx, px);
            let gy = blocks(b[1], b[3], cy, py);
            // an inclusion and a zero bit-plane tree per precinct
            let per = tree_nodes(gx, gy).saturating_mul(2);
            nodes = nodes.saturating_add(precincts.saturating_mul(per));
        }
    }
    nodes
}

/// Nodes of a tag tree over `gx` x `gy` leaves as dicom-toolkit-jpeg2000 builds it: every node
/// of a quadtree of `ceil(log2(max(gx, gy)))` levels.
fn tree_nodes(gx: u64, gy: u64) -> u64 {
    let Some(side) = gx.max(gy).max(1).checked_next_power_of_two() else {
        return u64::MAX;
    };
    // (4^(L+1) - 1) / 3
    match 4u64.checked_pow(side.ilog2() + 1) {
        Some(p) => (p - 1) / 3,
        None => u64::MAX,
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::none(0, 0, 1)]
    #[case::one(1, 1, 1)]
    #[case::two(2, 1, 5)]
    #[case::square_4(4, 4, 21)]
    #[case::five(5, 1, 85)]
    #[case::empty_side(0, 1485, 5_592_405)]
    #[case::thin(1, 1485, 5_592_405)]
    #[case::huge(u64::MAX, 1, u64::MAX)]
    fn tree_nodes_of_grids(#[case] gx: u64, #[case] gy: u64, #[case] want: u64) {
        assert_eq!(tree_nodes(gx, gy), want);
    }
}
