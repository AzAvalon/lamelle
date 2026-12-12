//! JPEG XR (ITU-T T.832), as Zeiss CZI subblocks store it: lamelle-jxr, pure Rust, jxrlib's
//! pixels. The size and layout are read from the stream's headers and checked against what the
//! caller expects before any pixel is decoded, and the decoder allocates no more than the
//! expected image. One decoder a thread: it keeps its working memory between tiles.

use std::cell::RefCell;

use lamelle_jxr::{DecodeOptions, Decoder, Limits, PixelFormat, SampleType};

use crate::core::error::{CodecName, Result, decode_err};

use super::{
    check::check_size,
    env::{Env, Tile},
};

thread_local! {
    static DECODER: RefCell<Decoder> = RefCell::new(Decoder::new());
}

/// A `width` x `height` image of three colour samples, 8-bit (`wide` false) or 16-bit (`wide`
/// true, reduced to its high byte), to RGB. Anything else in the stream is an error.
pub(crate) fn decode_rgb(
    env: Env<'_>,
    data: &[u8],
    width: u32,
    height: u32,
    wide: bool,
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
    let opts = DecodeOptions {
        format: PixelFormat::Rgb,
        limits: Limits {
            max_pixels: u64::from(width) * u64::from(height),
            ..Limits::default()
        },
        ..DecodeOptions::default()
    };
    let (n, stride) = (width as usize * height as usize * 3, width as usize * 3);
    let err = |e| decode_err(CodecName::JpegXr, e);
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
        Ok(Tile::new(width, height, out))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::env::{TestEnv, TestTile};

    /// The decode with the codec tests' arguments, on buffers and limits of its own.
    fn decode_rgb(data: &[u8], width: u32, height: u32, wide: bool) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode_rgb(t.env(), data, width, height, wide).map(TestTile::from)
    }

    #[test]
    fn not_jpeg_xr() {
        assert!(decode_rgb(b"II\xbc\x01garbage", 4, 4, false).is_err());
        assert!(decode_rgb(&[], 4, 4, false).is_err());
        assert!(decode_rgb(&[0xff; 64], 1 << 20, 1 << 20, true).is_err());
    }
}
