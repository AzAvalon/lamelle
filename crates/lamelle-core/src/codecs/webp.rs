//! WebP images, lossless and lossy, as Zarr chunks can hold them.

use std::io::Cursor;

use image_webp::WebPDecoder;

use crate::core::{
    cursor::{saturating_usize, to_usize},
    error::{CodecName, Result, decode_err},
};

use super::{
    check::check_size,
    env::{Env, Tile},
    fields::{le_u16, le_u32},
};

/// A still WebP image of `width` x `height` pixels, refused before it is decoded when its header
/// says otherwise, or has transparency: the chunks it is read from hold red, green and blue.
pub(super) fn decode_webp(env: Env<'_>, data: &[u8], width: u32, height: u32) -> Result<Tile> {
    let failed = |e: image_webp::DecodingError| decode_err(CodecName::Webp, e);
    let mut dec = WebPDecoder::new(Cursor::new(data)).map_err(failed)?;
    let (w, h) = dec.dimensions();
    if (w, h) != (width, height) {
        return Err(decode_err(
            CodecName::Webp,
            format!("{w}x{h} pixels, {width}x{height} expected"),
        ));
    }
    if dec.is_animated() {
        return Err(decode_err(CodecName::Webp, "unsupported: an animation"));
    }
    check_size(CodecName::Webp, u64::from(w), u64::from(h), env.limits)?;
    if frame_size(data).is_some_and(|size| size != (w, h)) {
        return Err(decode_err(
            CodecName::Webp,
            "a frame of another size than its image",
        ));
    }
    if dec.has_alpha() {
        return Err(decode_err(
            CodecName::Webp,
            "an image with transparency, in a chunk of 3 colours",
        ));
    }
    let n = to_usize((u64::from(w) * u64::from(h)).saturating_mul(3))?;
    let mut buf = env.bufs.for_overwrite::<u8>(n);
    dec.read_image(&mut buf).map_err(failed)?;
    Ok(Tile::new(w, h, buf))
}

/// The size in the header of the lossy frame of a WebP file, `None` when it has none. An extended
/// file states the size of its image too, and the decoder allocates the frame's before it compares
/// them.
fn frame_size(data: &[u8]) -> Option<(u32, u32)> {
    // "RIFF", the length, "WEBP"; then the chunks: a name, a length, the bytes, padded to 2
    let mut at = 12usize;
    loop {
        let name = data.get(at..at.checked_add(4)?)?;
        let body = at.checked_add(8)?;
        if name == b"VP8 " {
            // the frame tag and the start code, then 14 bits each
            let side = |i: usize| {
                let at = body.checked_add(i)?;
                le_u16(data, at).map(|v| u32::from(v & 0x3fff))
            };
            return side(6).zip(side(8));
        }
        let len = saturating_usize(le_u32(data, at.checked_add(4)?)?);
        at = body.checked_add(len)?.checked_add(len & 1)?;
    }
}

/// The size a WebP image declares.
pub(super) fn size(data: &[u8]) -> Result<(u32, u32)> {
    WebPDecoder::new(Cursor::new(data))
        .map(|d| d.dimensions())
        .map_err(|e| decode_err(CodecName::Webp, e))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::{
        codecs::env::TestEnv,
        core::{buf::BufPool, error::ErrorKind},
    };

    const W: u32 = 37;
    const H: u32 = 21;

    fn pixels(samples: usize) -> Vec<u8> {
        (0..W as usize * H as usize * samples)
            .map(|i| (i * i / 7) as u8)
            .collect()
    }

    /// `pixels` as a lossless image.
    fn lossless(pixels: &[u8], color: image_webp::ColorType) -> Vec<u8> {
        let mut out = Vec::new();
        image_webp::WebPEncoder::new(&mut out)
            .encode(pixels, W, H, color)
            .unwrap();
        out
    }

    fn decode(data: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
        let mut t = TestEnv::new();
        // a byte the decoder leaves unwritten shows
        t.bufs = BufPool::holding(0xa5);
        decode_webp(t.env(), data, w, h).map(|t| t.data.into_vec())
    }

    #[test]
    fn lossless_pixels_come_back() {
        let rgb = pixels(3);
        let got = decode(&lossless(&rgb, image_webp::ColorType::Rgb8), W, H);
        assert!(got.unwrap() == rgb);
    }

    #[test]
    fn transparency_is_refused() {
        let data = lossless(&pixels(4), image_webp::ColorType::Rgba8);
        let e = decode(&data, W, H).unwrap_err();
        assert!(e.to_string().contains("transparency"), "{e}");
    }

    #[rstest]
    #[case::wider(W - 1, H)]
    #[case::smaller(W, H + 1)]
    fn another_size_is_refused(#[case] w: u32, #[case] h: u32) {
        let data = lossless(&pixels(3), image_webp::ColorType::Rgb8);
        assert_eq!(decode(&data, w, h).unwrap_err().kind(), ErrorKind::BadInput);
    }

    #[test]
    fn cut_images_are_errors() {
        let data = lossless(&pixels(3), image_webp::ColorType::Rgb8);
        for n in 0..data.len() - 2 {
            assert!(decode(&data[..n], W, H).is_err(), "{n} bytes");
        }
        assert_eq!(size(&data).unwrap(), (W, H));
    }

    /// An extended file of 37 x 21 pixels whose lossy frame says 16,383 x 16,383.
    #[test]
    fn a_frame_larger_than_its_image_is_refused() {
        let mut data = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0".to_vec();
        data.extend_from_slice(&[W as u8 - 1, 0, 0, H as u8 - 1, 0, 0]);
        data.extend_from_slice(b"VP8 \x0a\0\0\0\x10\0\0\x9d\x01\x2a\xff\x3f\xff\x3f");
        let len = u32::try_from(data.len() - 8).unwrap();
        data[4..8].copy_from_slice(&len.to_le_bytes());
        assert_eq!(frame_size(&data), Some((16383, 16383)));
        let e = decode(&data, W, H).unwrap_err();
        assert!(e.to_string().contains("another size"), "{e}");
    }
}
