//! Tiled TIFFs with chosen bad tiles, deflate streams without a compressor, and an exact check
//! of every pixel of a window.

use crate::slides::{MACRO_JPEG, pixel, tiff_bytes, tiled_tiff};

/// A zlib stream of `data` in stored (uncompressed) deflate blocks: a valid deflate tile without
/// a compressor.
pub fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut z = vec![0x78, 0x01];
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[]]
    } else {
        data.chunks(65535).collect()
    };
    for (i, c) in chunks.iter().enumerate() {
        z.push(u8::from(i + 1 == chunks.len()));
        let n = c.len() as u16;
        z.extend_from_slice(&n.to_le_bytes());
        z.extend_from_slice(&(!n).to_le_bytes());
        z.extend_from_slice(c);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &v in data {
        a = (a + u32::from(v)) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    z
}

/// The raw RGB bytes of tile (`c`, `r`) of [`tiff_bytes`]' pattern, `t` x `t`.
pub fn raw_tile(c: u32, r: u32, t: u32) -> Vec<u8> {
    let mut d = Vec::with_capacity((t * t * 3) as usize);
    for y in 0..t {
        for x in 0..t {
            d.extend_from_slice(&pixel(i64::from(c * t + x), i64::from(r * t + y)));
        }
    }
    d
}

/// A deflate stream whose first block has the reserved type 3: every inflater refuses it.
pub const BAD_DEFLATE: [u8; 8] = [0x78, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];

/// How a tile of a test slide is damaged.
#[derive(Clone, Copy, Debug)]
pub enum Damage {
    /// Its offset points past the end of the file: the fetch fails.
    PastEof,
    /// Its deflate stream is invalid: the decode fails.
    BadDeflate,
}

impl Damage {
    /// A substring of the `Display` of the error a read of the tile must fail with.
    pub fn message(self) -> &'static str {
        match self {
            Damage::PastEof => "past the end",
            Damage::BadDeflate => "deflate decode error",
        }
    }
}

/// A `w` x `h` tiled TIFF of [`tiff_bytes`]' pattern, `t` x `t` tiles, the tiles in `bad`
/// (col, row) damaged by `damage`.
pub fn damaged_tiff(w: u32, h: u32, t: u32, bad: &[(u32, u32)], damage: Damage) -> Vec<u8> {
    match damage {
        Damage::PastEof => {
            let mut f = tiff_bytes(w, h, t);
            let n = (w.div_ceil(t) * h.div_ceil(t)) as usize;
            assert!(n > 1, "offsets inline for one tile");
            let offsets = f.len() - 8 * n;
            let past = f.len() as u32 + 1000;
            for &(c, r) in bad {
                let at = offsets + 4 * (r * w.div_ceil(t) + c) as usize;
                f[at..at + 4].copy_from_slice(&past.to_le_bytes());
            }
            f
        }
        Damage::BadDeflate => tiled_tiff(w, h, t, &[(259, 3, 1, 8)], |c, r| {
            if bad.contains(&(c, r)) {
                BAD_DEFLATE.to_vec()
            } else {
                zlib_stored(&raw_tile(c, r, t))
            }
        }),
    }
}

/// Decoded pixels: rows packed top to bottom, 3 bytes per pixel (RGB) or 4 (RGBA, not
/// premultiplied).
#[derive(Clone, Copy, Debug)]
pub struct Raster<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    /// 3 for RGB, 4 for RGBA.
    pub bytes_per_pixel: usize,
}

/// Asserts every pixel of `img`, the window (`x`, `y`) of a `lw` x `lh` level holding
/// [`pixel`] of (x * `scale`, y * `scale`): the pattern inside, the background outside (white
/// for RGB, transparent black for RGBA).
#[allow(clippy::too_many_arguments)]
pub fn assert_window(img: Raster<'_>, x: i64, y: i64, lw: u64, lh: u64, scale: i64, what: &str) {
    let bpp = img.bytes_per_pixel;
    assert!(bpp == 3 || bpp == 4, "{what}: {bpp} bytes per pixel");
    assert_eq!(
        img.data.len(),
        img.width as usize * img.height as usize * bpp,
        "{what}: buffer length"
    );
    for j in 0..i64::from(img.height) {
        for i in 0..i64::from(img.width) {
            let (gx, gy) = (x.wrapping_add(i), y.wrapping_add(j));
            let o = ((j * i64::from(img.width) + i) as usize) * bpp;
            let got = &img.data[o..o + bpp];
            let inside = (0..lw as i64).contains(&gx) && (0..lh as i64).contains(&gy);
            let want: Vec<u8> = match (inside, bpp) {
                (true, 3) => pixel(gx * scale, gy * scale).to_vec(),
                (true, _) => {
                    let [r, g, b] = pixel(gx * scale, gy * scale);
                    vec![r, g, b, 255]
                }
                (false, 3) => vec![255; 3],
                (false, _) => vec![0; 4],
            };
            assert_eq!(got, &want[..], "{what}: pixel ({gx}, {gy})");
        }
    }
}

/// A 32 x 16 JPEG-tiled image of 16-pixel tiles whose first tile holds a 24 x 16 JPEG (a
/// decoded tile larger than its grid cell, as JPEG's padding to whole blocks allows), the second
/// tile `second` (absent when empty).
pub fn wide_jpeg_tiles(second: &[u8]) -> Vec<u8> {
    tiled_tiff(32, 16, 16, &[(259, 3, 1, 7), (262, 3, 1, 6)], |c, _| {
        if c == 0 {
            MACRO_JPEG.to_vec()
        } else {
            second.to_vec()
        }
    })
}
