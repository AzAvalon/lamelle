//! JPEG XR (ITU-T T.832), as Zeiss CZI subblocks store it: lamelle-jxr, pure Rust, jxrlib's
//! pixels. The size and layout are read from the stream's headers and checked against what the
//! caller expects before any pixel is decoded, and the decoder allocates no more than the
//! expected image. One decoder a thread: it keeps its working memory between tiles.

use std::cell::RefCell;

use lamelle_jxr::{DecodeOptions, Decoder, Limits, PixelFormat, Region, SampleType};

use crate::core::{
    error::{CodecName, Result, decode_err},
    geom::Rect,
};

use super::{
    check::check_size,
    env::{Env, Tile, clip},
};

thread_local! {
    static DECODER: RefCell<Decoder> = RefCell::new(Decoder::new());
}

/// A `width` x `height` image of three colour samples, 8-bit (`wide` false) or 16-bit (`wide`
/// true, reduced to its high byte), to RGB. Anything else in the stream is an error. With a
/// `region`, the pixels of the region cut to the image only, each as the whole decode gives it:
/// the decoder decodes the macroblocks the region and its filters reach, in the stream's tiles
/// it touches. When that decode fails, the image is decoded whole and cut: an error is then the
/// whole decode's. A region that misses the image is the whole decode cut (no pixel), so a
/// stream the whole decode refuses is refused there too.
pub(crate) fn decode_rgb(
    env: Env<'_>,
    data: &[u8],
    width: u32,
    height: u32,
    wide: bool,
    region: Option<Rect>,
) -> Result<Tile> {
    check_size(
        CodecName::JpegXr,
        u64::from(width),
        u64::from(height),
        env.limits,
    )?;
    let want = if wide {
        SampleType::U16
    } else {
        SampleType::U8
    };
    let h = lamelle_jxr::read_header(data).map_err(|e| decode_err(CodecName::JpegXr, e))?;
    if (h.width, h.height, h.channels, h.sample) != (width, height, 3, want) {
        return Err(decode_err(
            CodecName::JpegXr,
            format!(
                "{}x{} pixels of {} {:?} samples, {width}x{height} of 3 {want:?} expected",
                h.width, h.height, h.channels, h.sample
            ),
        ));
    }
    let Some(region) = region else {
        return decode_part(env, data, width, height, wide, None);
    };
    // the region cut to the image; one that misses it is the whole decode cut, so the stream
    // is decoded (and checked) as for any other region
    let (x, y, w, h) = clip(region, width, height);
    if w == 0 || h == 0 || (w, h) == (width, height) {
        return Ok(decode_part(env, data, width, height, wide, None)?.crop(env, region));
    }
    let part = Region {
        x,
        y,
        width: w,
        height: h,
    };
    // A region the decoder fails on is decoded whole and cut, as JPEG 2000's is: a fault of the
    // region decode costs time, never a read, and an error is the whole decode's.
    match decode_part(env, data, width, height, wide, Some(part)) {
        Ok(t) if (t.width, t.height) == (w, h) => Ok(t),
        _ => {
            #[cfg(test)]
            FALLBACKS.set(FALLBACKS.get() + 1);
            Ok(decode_part(env, data, width, height, wide, None)?.crop(env, region))
        }
    }
}

#[cfg(test)]
thread_local! {
    /// The tests' switch: the decoder's region decode fails, as a bug of it would.
    static FAIL_REGIONS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Region decodes that fell back to the whole decode, on this thread.
    static FALLBACKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The pixels of `region` of the image (the whole image without one), decoded by lamelle-jxr,
/// whose size and layout [`decode_rgb`] checked.
fn decode_part(
    env: Env<'_>,
    data: &[u8],
    width: u32,
    height: u32,
    wide: bool,
    region: Option<Region>,
) -> Result<Tile> {
    let err = |e| decode_err(CodecName::JpegXr, e);
    #[cfg(test)]
    if region.is_some() && FAIL_REGIONS.get() {
        return Err(decode_err(CodecName::JpegXr, "region decode failed (test)"));
    }
    let (out_w, out_h) = region.map_or((width, height), |r| (r.width, r.height));
    let opts = DecodeOptions {
        format: PixelFormat::Rgb,
        region,
        limits: Limits {
            max_pixels: u64::from(width) * u64::from(height),
            ..Limits::default()
        },
        ..DecodeOptions::default()
    };
    let (n, stride) = (out_w as usize * out_h as usize * 3, out_w as usize * 3);
    let mut out = env.bufs.empty::<u8>(n);
    DECODER.with_borrow_mut(|d| {
        if wide {
            let mut px = env.bufs.empty::<u16>(n);
            px.resize(n, 0);
            d.decode_into_u16(data, &opts, &mut px, stride)
                .map_err(err)?;
            out.extend(px.iter().map(|&v| (v >> 8) as u8));
        } else {
            out.resize(n, 0);
            d.decode_into(data, &opts, &mut out, stride).map_err(err)?;
        }
        Ok(Tile::new(out_w, out_h, out))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::env::{TestEnv, TestTile};

    /// The decode with the codec tests' arguments, on buffers and limits of its own.
    fn decode_rgb(data: &[u8], width: u32, height: u32, wide: bool) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode_rgb(t.env(), data, width, height, wide, None).map(TestTile::from)
    }

    #[test]
    fn not_jpeg_xr() {
        assert!(decode_rgb(b"II\xbc\x01garbage", 4, 4, false).is_err());
        assert!(decode_rgb(&[], 4, 4, false).is_err());
        assert!(decode_rgb(&[0xff; 64], 1 << 20, 1 << 20, true).is_err());
    }

    /// A region of a CZI JPEG XR subblock (390 x 393, 2 x 2 tiles of the stream, overlap 1) is
    /// the whole decode cut to it, pixel for pixel: corners at odd places, across the stream's
    /// tiles, over the edges, past the image; nothing for a region that misses the image.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn regions_are_the_whole_decode_cut() {
        // the fuzz target's 5 bytes of front (sample width, size) before the stream
        let data = &include_bytes!("../../fuzz/seeds/jpegxr/czi-390x393")[5..];
        let h = lamelle_jxr::read_header(data).unwrap();
        let (w, hh) = (h.width, h.height);
        let whole = decode_rgb(data, w, hh, false).unwrap();
        let t = TestEnv::new();
        let (wi, hi) = (i64::from(w), i64::from(hh));
        for r in [
            Rect::new(0, 0, w, hh),
            Rect::new(1, 1, 3, 5),
            Rect::new(17, 33, 101, 77),
            Rect::new(199, 190, 40, 40),
            Rect::new(wi - 1, hi - 1, 1, 1),
            Rect::new(wi - 9, 5, 30, 12),
            Rect::new(3, hi - 2, 15, 9),
            Rect::new(-4, -7, 20, 20),
            Rect::new(0, 100, w, 1),
            Rect::new(255, 0, 1, hh),
            Rect::new(wi, 0, 5, 5),
        ] {
            let part = super::decode_rgb(t.env(), data, w, hh, false, Some(r))
                .map(TestTile::from)
                .unwrap();
            let (x, y, cw, ch) = clip(r, w, hh);
            let mut px = Vec::new();
            for row in y..y + ch {
                let at = (row * w + x) as usize * 3;
                px.extend_from_slice(&whole.data[at..at + cw as usize * 3]);
            }
            assert_eq!((part.width, part.height), (cw, ch), "{r:?}");
            assert!(part.data == px, "{r:?}: pixels differ");
        }
        assert_eq!(
            FALLBACKS.get(),
            0,
            "every region decoded by the decoder's region decode"
        );
    }

    /// The seed's stream, its size, and its whole decode.
    fn seed() -> (&'static [u8], u32, u32, TestTile) {
        let data = &include_bytes!("../../fuzz/seeds/jpegxr/czi-390x393")[5..];
        let h = lamelle_jxr::read_header(data).unwrap();
        let whole = decode_rgb(data, h.width, h.height, false).unwrap();
        (data, h.width, h.height, whole)
    }

    /// A region decode that fails gives the whole decode cut to the region: the same pixels,
    /// each region once decoded whole.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn failed_region_decodes_are_the_whole_decode_cut() {
        let (data, w, h, whole) = seed();
        let t = TestEnv::new();
        FAIL_REGIONS.set(true);
        FALLBACKS.set(0);
        let regions = [
            Rect::new(1, 1, 3, 5),
            Rect::new(17, 33, 101, 77),
            Rect::new(-4, -7, 20, 20),
        ];
        for r in regions {
            let part = super::decode_rgb(t.env(), data, w, h, false, Some(r))
                .map(TestTile::from)
                .unwrap();
            let (x, y, cw, ch) = clip(r, w, h);
            let mut px = Vec::new();
            for row in y..y + ch {
                let at = (row * w + x) as usize * 3;
                px.extend_from_slice(&whole.data[at..at + cw as usize * 3]);
            }
            assert_eq!((part.width, part.height), (cw, ch), "{r:?}");
            assert!(part.data == px, "{r:?}: pixels differ");
        }
        FAIL_REGIONS.set(false);
        assert_eq!(FALLBACKS.get(), 3);
    }

    /// A damaged stream (its header whole) fails a region read as it fails the whole read,
    /// with the same kind of error, when the region decode fails too (the whole decode's error),
    /// and for a region that misses the image (the stream is decoded): a region is no way past
    /// a stream the whole decode refuses, unless it reads none of the damage.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn a_cut_stream_fails_regions_as_it_fails_the_whole() {
        let (data, w, h, _) = seed();
        // the stream with bytes of its second half overwritten, its header whole
        let cut = (5..10)
            .flat_map(|k| [0x00u8, 0xff].map(|b| (k, b)))
            .map(|(k, b)| {
                let mut c = data.to_vec();
                let at = data.len() * k / 10;
                c[at..at + 64].fill(b);
                c
            })
            .find(|c| lamelle_jxr::read_header(c).is_ok() && decode_rgb(c, w, h, false).is_err())
            .expect("a damaged stream whose header reads");
        let cut = &cut[..];
        let whole = decode_rgb(cut, w, h, false).unwrap_err().kind();
        let t = TestEnv::new();
        for (fail, r) in [
            (true, Rect::new(1, 1, 3, 5)),
            (true, Rect::new(300, 300, 50, 50)),
            (true, Rect::new(i64::from(w), 0, 5, 5)),
            (false, Rect::new(i64::from(w), 0, 5, 5)),
            (false, Rect::new(-9, 3, 5, 5)),
        ] {
            FAIL_REGIONS.set(fail);
            let got = super::decode_rgb(t.env(), cut, w, h, false, Some(r))
                .map(TestTile::from)
                .unwrap_err();
            FAIL_REGIONS.set(false);
            assert_eq!(got.kind(), whole, "{r:?}, region decode fails {fail}");
        }
    }
}
