//! Uncompressed 24-bit BMP images, as MIRAX can store them.

use crate::core::{
    buf::append_with,
    error::{CodecName, Result, decode_err},
    simd::bgr8_to_rgb8,
};

use super::{
    env::{Env, Tile},
    fields::{le_i32, le_u16, le_u32},
};

/// Uncompressed 24-bit bottom-up BMP.
pub(super) fn decode_bmp(env: Env<'_>, d: &[u8], w: u32, h: u32) -> Result<Tile> {
    if d.len() < 54 || &d[..2] != b"BM" {
        return Err(decode_err(CodecName::Bmp, "no header"));
    }
    // pixel data offset; width, height, bits per pixel and compression of the info header
    let (Some(pixel_off), Some(bw), Some(bh), Some(bpp), Some(compression)) = (
        le_u32(d, 10),
        le_i32(d, 18),
        le_i32(d, 22),
        le_u16(d, 28),
        le_u32(d, 30),
    ) else {
        return Err(decode_err(CodecName::Bmp, "no header"));
    };
    let pixel_off = pixel_off as usize;
    if bw as u32 != w || bh.unsigned_abs() != h || bpp != 24 || compression != 0 {
        return Err(decode_err(
            CodecName::Bmp,
            format!("BMP: {bw}x{bh} {bpp} bpp, expected {w}x{h} 24 bpp"),
        ));
    }
    // checked: the sums overflow a 32-bit usize for an offset or size near 4 GiB
    let row = (w as usize)
        .checked_mul(3)
        .and_then(|n| n.checked_next_multiple_of(4))
        .filter(|r| {
            r.checked_mul(h as usize)
                .and_then(|n| n.checked_add(pixel_off))
                .is_some_and(|end| end <= d.len())
        });
    let Some(row) = row else {
        return Err(decode_err(CodecName::Bmp, "truncated"));
    };
    let mut out = env.bufs.empty::<u8>(w as usize * h as usize * 3);
    for y in 0..h as usize {
        let src_y = if bh > 0 { h as usize - 1 - y } else { y };
        let s = &d[pixel_off + src_y * row..][..w as usize * 3];
        // BGR to RGB while copying: one pass
        append_with(&mut out, s.len(), 3, |at, o| bgr8_to_rgb8(&s[at..], o));
    }
    Ok(Tile::new(w, h, out))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::codecs::env::{TestEnv, TestTile};

    /// The decode with the recorded tests' arguments, on buffers and limits of its own.
    fn decode_bmp(d: &[u8], w: u32, h: u32) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode_bmp(t.env(), d, w, h).map(TestTile::from)
    }

    /// A 24-bit BMP: rows bottom-up (`h` > 0) or top-down, padded to 4 bytes, BGR.
    fn bmp(w: u32, h: i32, f: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        let rows = h.unsigned_abs();
        let row = (w as usize * 3).div_ceil(4) * 4;
        let mut d = vec![0u8; 54];
        d[..2].copy_from_slice(b"BM");
        d[10..14].copy_from_slice(&54u32.to_le_bytes());
        d[18..22].copy_from_slice(&w.to_le_bytes());
        d[22..26].copy_from_slice(&h.to_le_bytes());
        d[28..30].copy_from_slice(&24u16.to_le_bytes());
        for i in 0..rows {
            let y = if h > 0 { rows - 1 - i } else { i };
            let mut r: Vec<u8> = (0..w).flat_map(|x| f(x, y)).collect();
            r.resize(row, 0xee);
            d.extend_from_slice(&r);
        }
        d
    }

    fn px(x: u32, y: u32) -> [u8; 3] {
        [x as u8, y as u8, (x * 10 + y) as u8]
    }

    #[rstest]
    #[case::bottom_up(3, 2)]
    #[case::top_down(3, -2)]
    #[case::one_pixel(1, 1)]
    #[case::padded_two(2, 3)]
    #[case::no_padding(4, 1)]
    #[case::five(5, -5)]
    fn bmp_rows(#[case] w: u32, #[case] h: i32) {
        let t = decode_bmp(&bmp(w, h, px), w, h.unsigned_abs()).unwrap();
        let want: Vec<u8> = (0..h.unsigned_abs())
            .flat_map(|y| {
                (0..w).flat_map(move |x| {
                    let [b, g, r] = px(x, y);
                    [r, g, b]
                })
            })
            .collect();
        assert_eq!(&t.data[..], &want[..]);
    }

    #[rstest]
    #[case::empty(Vec::new(), "no header")]
    #[case::fifty_three_bytes(bmp(1, 1, px)[..53].to_vec(), "no header")]
    #[case::not_bm({ let mut b = bmp(1, 1, px); b[1] = b'X'; b }, "no header")]
    #[case::width(bmp(2, 1, px), "BMP: 2x1 24 bpp, expected 1x1 24 bpp")]
    #[case::height(bmp(1, 2, px), "BMP: 1x2 24 bpp, expected 1x1 24 bpp")]
    #[case::bpp_32({ let mut b = bmp(1, 1, px); b[28] = 32; b }, "BMP: 1x1 32 bpp, expected 1x1 24 bpp")]
    #[case::compressed({ let mut b = bmp(1, 1, px); b[30] = 1; b }, "BMP: 1x1 24 bpp, expected 1x1 24 bpp")]
    #[case::height_min({ let mut b = bmp(1, 1, px); b[22..26].copy_from_slice(&i32::MIN.to_le_bytes()); b }, "BMP: 1x-2147483648 24 bpp")]
    #[case::cut_by_one({ let mut b = bmp(1, 1, px); b.pop(); b }, "truncated")]
    #[case::pixels_far_away({ let mut b = bmp(1, 1, px); b[10..14].copy_from_slice(&u32::MAX.to_le_bytes()); b }, "truncated")]
    fn bmp_refused(#[case] d: Vec<u8>, #[case] what: &str) {
        let e = decode_bmp(&d, 1, 1).err().unwrap().to_string();
        assert!(e.contains(what), "{e}");
    }

    /// Pixel data offset inside the header: the header bytes are read as pixels.
    #[test]
    fn bmp_pixel_offset_in_the_header() {
        let mut b = bmp(1, 1, px);
        b[10..14].copy_from_slice(&0u32.to_le_bytes());
        let t = decode_bmp(&b, 1, 1).unwrap();
        assert_eq!(&t.data[..], &[0, b'M', b'B']);
    }
}
