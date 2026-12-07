//! JPEG XR (ITU-T T.832), as Zeiss CZI subblocks store it: the pure-Rust, `forbid(unsafe_code)`
//! port of jxrlib's decoder (openreadout-jpegxr), bit-exact with jxrlib. The size and layout are
//! read from the stream's headers and checked against what the caller expects before any pixel
//! is decoded, and the decoder allocates no more than the expected image.

use openreadout_jpegxr::{self as jxr, SampleType};

use crate::core::{
    buf::append_with,
    error::{CodecName, Result, decode_err},
};

use super::{
    check::check_size,
    env::{Env, Tile},
};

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
    let info = jxr::probe(data).map_err(|e| decode_err(CodecName::JpegXr, e))?;
    if (info.width, info.height, info.channels, info.sample) != (width, height, 3, want) {
        return Err(decode_err(
            CodecName::JpegXr,
            format!(
                "{}x{} pixels of {} {:?} samples, {width}x{height} of 3 {want:?} expected",
                info.width, info.height, info.channels, info.sample
            ),
        ));
    }
    let n = width as usize * height as usize * 3;
    let img = jxr::decode(data, n * want.bytes()).map_err(|e| decode_err(CodecName::JpegXr, e))?;
    if img.data.len() != n * want.bytes() {
        return Err(decode_err(CodecName::JpegXr, "short image"));
    }
    // samples in B, G, R or R, G, B order; 16-bit ones little-endian
    let (step, hi) = if wide { (6, 1) } else { (3, 0) };
    let (r, b) = if img.bgr { (2, 0) } else { (0, 2) };
    let mut out = env.bufs.empty::<u8>(n);
    append_with(&mut out, n, 3, |at, o| {
        let px = img.data[at / 3 * step..].chunks_exact(step);
        for (o, p) in o.as_chunks_mut::<3>().0.iter_mut().zip(px) {
            let s = |c: usize| p[c * (step / 3) + hi];
            *o = [s(r), s(1), s(b)];
        }
    });
    Ok(Tile::new(width, height, out))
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
