//! PNG images, as MIRAX can store them.

use crate::core::{
    buf::PoolBuf,
    error::{CodecName, Result, decode_err},
    simd::gray_alpha8_to_rgb8,
};

use super::{
    check::check_size,
    env::{Env, Tile},
    expand::{drop_extra_samples, gray_pixels},
};

/// A PNG of `width` x `height` pixels (refused before decoding when its header says otherwise), as
/// RGB. With `only`, an image of another number of colours (3 or 1), with transparency or of 16
/// bits is refused too; without, it is converted.
pub(super) fn decode_png(
    env: Env<'_>,
    data: &[u8],
    width: u32,
    height: u32,
    only: Option<u8>,
) -> Result<Tile> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(data));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = dec.read_info().map_err(|e| decode_err(CodecName::Png, e))?;
    let (w, h) = (r.info().width, r.info().height);
    if (w, h) != (width, height) {
        return Err(decode_err(
            CodecName::Png,
            format!("{w}x{h} pixels, {width}x{height} expected"),
        ));
    }
    check_size(CodecName::Png, u64::from(w), u64::from(h), env.limits)?;
    let n = r
        .output_buffer_size()
        .ok_or_else(|| decode_err(CodecName::Png, "too large"))?;
    let (color_type, _) = r.output_color_type();
    if let Some(colors) = only {
        let is_same = match color_type {
            png::ColorType::Rgb => colors == 3,
            png::ColorType::Grayscale => colors == 1,
            _ => false,
        };
        let (stored, depth) = (r.info().color_type, r.info().bit_depth);
        if !is_same || depth == png::BitDepth::Sixteen {
            return Err(decode_err(
                CodecName::Png,
                format!(
                    "{stored:?} samples of {} bits, in a chunk of {colors} colours of 8",
                    depth as u8
                ),
            ));
        }
    }
    let buf = if r.info().interlaced {
        // the passes are combined in the buffer: it starts zeroed
        let mut buf = vec![0; n];
        r.next_frame(&mut buf)
            .map_err(|e| decode_err(CodecName::Png, e))?;
        PoolBuf::detached(buf)
    } else {
        // rows appended as they are decoded
        let mut buf = env.bufs.empty::<u8>(n);
        while let Some(row) = r.next_row().map_err(|e| decode_err(CodecName::Png, e))? {
            buf.extend_from_slice(row.data());
        }
        if buf.len() != n {
            return Err(decode_err(CodecName::Png, "truncated image"));
        }
        buf
    };
    if color_type == png::ColorType::Rgb {
        return Ok(Tile::new(w, h, buf));
    }
    Ok(Tile::vec(w, h, to_rgb(color_type, &buf)?))
}

/// The RGB pixels of `px`, decoded samples of `color_type` (not RGB), into pre-sized output in
/// the loops the TIFF samples take.
fn to_rgb(color_type: png::ColorType, px: &[u8]) -> Result<Vec<u8>> {
    Ok(match color_type {
        png::ColorType::Rgb => px.to_vec(),
        png::ColorType::Rgba => drop_extra_samples(px, 4),
        png::ColorType::Grayscale => gray_pixels(px, 0),
        png::ColorType::GrayscaleAlpha => {
            let mut out = vec![0u8; px.len() / 2 * 3];
            gray_alpha8_to_rgb8(px, &mut out);
            out
        }
        png::ColorType::Indexed => return Err(decode_err(CodecName::Png, "palette not expanded")),
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::codecs::env::{TestEnv, TestTile};

    /// The decode with the codec tests' arguments, on buffers and limits of its own.
    fn decode_png(data: &[u8], width: u32, height: u32) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode_png(t.env(), data, width, height, None).map(TestTile::from)
    }

    /// A `w` x `h` RGB PNG.
    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(Rgb);
        let mut wr = e.write_header().unwrap();
        wr.write_image_data(&vec![9; (w * h * 3) as usize]).unwrap();
        wr.finish().unwrap();
        out
    }

    /// A PNG of another size than its level's images is refused from its header, before its
    /// pixels are allocated.
    #[test]
    fn png_size_checked_before_decoding() {
        let t = decode_png(&png(4, 3), 4, 3).unwrap();
        assert_eq!((t.width, t.height, t.data.len()), (4, 3, 36));
        let e = decode_png(&png(4, 3), 256, 256).err().unwrap().to_string();
        assert!(e.contains("4x3 pixels, 256x256 expected"), "{e}");
    }

    /// A 2 x 2 PNG of the colour type and depth given, samples as written.
    fn png_of(color: png::ColorType, depth: png::BitDepth, samples: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, 2, 2);
        e.set_color(color);
        e.set_depth(depth);
        if color == Indexed {
            e.set_palette(vec![10, 20, 30, 40, 50, 60]);
        }
        let mut wr = e.write_header().unwrap();
        wr.write_image_data(samples).unwrap();
        wr.finish().unwrap();
        out
    }

    use png::{
        BitDepth::{Eight, Sixteen},
        ColorType::{Grayscale, GrayscaleAlpha, Indexed, Rgb, Rgba},
    };

    #[rstest]
    #[case::rgb(Rgb, Eight, (1..=12).collect(), (1..=12).collect())]
    #[case::rgba(Rgba, Eight, (1..=16).collect(), vec![1, 2, 3, 5, 6, 7, 9, 10, 11, 13, 14, 15])]
    #[case::grey(Grayscale, Eight, vec![0, 9, 128, 255], vec![0, 0, 0, 9, 9, 9, 128, 128, 128, 255, 255, 255])]
    #[case::grey_alpha(GrayscaleAlpha, Eight, vec![1, 0, 2, 0, 3, 0, 4, 255], vec![1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4, 4])]
    #[case::rgb_16(Rgb, Sixteen, (0..24).map(|i| if i % 2 == 0 { i as u8 * 10 } else { 0xff }).collect(), (0..12).map(|i| i as u8 * 20).collect())]
    #[case::palette(Indexed, Eight, vec![0, 1, 1, 0], vec![10, 20, 30, 40, 50, 60, 40, 50, 60, 10, 20, 30])]
    fn png_colour_types(
        #[case] color: png::ColorType,
        #[case] depth: png::BitDepth,
        #[case] samples: Vec<u8>,
        #[case] rgb: Vec<u8>,
    ) {
        let t = decode_png(&png_of(color, depth, &samples), 2, 2).unwrap();
        assert_eq!((t.width, t.height), (2, 2));
        assert_eq!(&t.data[..], &rgb[..]);
    }

    /// A chunk that holds 8 bits of `colors` colours takes no image of others.
    #[rstest]
    #[case::rgb(Rgb, Eight, 12, 3, true)]
    #[case::palette(Indexed, Eight, 4, 3, true)]
    #[case::grey(Grayscale, Eight, 4, 1, true)]
    #[case::rgb_of_16_bits(Rgb, Sixteen, 24, 3, false)]
    #[case::grey_of_16_bits(Grayscale, Sixteen, 8, 1, false)]
    #[case::grey_for_rgb(Grayscale, Eight, 4, 3, false)]
    #[case::rgb_for_grey(Rgb, Eight, 12, 1, false)]
    #[case::rgba(Rgba, Eight, 16, 3, false)]
    #[case::grey_alpha(GrayscaleAlpha, Eight, 8, 1, false)]
    fn only_the_samples_of_the_chunk(
        #[case] color: png::ColorType,
        #[case] depth: png::BitDepth,
        #[case] bytes: usize,
        #[case] colors: u8,
        #[case] is_read: bool,
    ) {
        let data = png_of(color, depth, &vec![1; bytes]);
        let t = TestEnv::new();
        let got = super::decode_png(t.env(), &data, 2, 2, Some(colors));
        assert_eq!(got.is_ok(), is_read);
        if let Err(e) = got {
            assert!(e.to_string().contains("in a chunk of"), "{e}");
        }
    }

    #[rstest]
    #[case::empty(Vec::new())]
    #[case::signature_only(png(4, 3)[..8].to_vec())]
    #[case::cut_in_the_data({ let p = png(4, 3); p[..p.len() - 20].to_vec() })]
    #[case::not_png(b"\x89PNX\r\n\x1a\n".to_vec())]
    fn png_refused(#[case] data: Vec<u8>) {
        let e = decode_png(&data, 4, 3).err().unwrap();
        assert!(matches!(e, crate::core::error::Error::Decode { .. }), "{e}");
    }
}
