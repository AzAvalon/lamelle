//! The JPEG 2000 decoder, the `j2k` crate (pure Rust): OpenJPEG's pixels within one level (its
//! 9/7 wavelet rounds with fused multiply-adds), reduced resolutions by wavelet level as
//! OpenJPEG decodes them. It decodes on the calling thread: the executor decodes chunks in
//! parallel.

use j2k::{CpuDecodeParallelism, Downscale, J2kDecoder, PixelFormat, Rect};

use crate::core::error::{CodecName, Error, Result, decode_err};

use super::{
    super::{
        check::check_frame,
        env::{Env, Tile},
    },
    codestream::MAX_COMPONENTS,
};

fn failed(e: j2k::J2kError) -> Error {
    decode_err(CodecName::J2k, format!("JPEG 2000: {e}"))
}

/// Decodes at 1/2^`reduce` of the resolution: the finest `reduce` wavelet levels are not
/// decoded (OpenJPEG's `cp_reduce`); `reduce` at most the codestream's levels. The image is the
/// area OpenJPEG decodes, `ceil(x1 / 2^reduce) - ceil(x0 / 2^reduce)` wide (likewise high).
pub(super) fn decode(
    env: Env<'_>,
    data: &[u8],
    ycbcr: bool,
    reduce: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    let mut dec = J2kDecoder::new(data).map_err(failed)?;
    dec.set_cpu_decode_parallelism(CpuDecodeParallelism::Serial);
    let info = dec.info();
    let ((w, h), comps) = (info.dimensions, info.components);
    // what the decoder will allocate for, checked again on its own reading of the header
    check_frame(
        CodecName::J2k,
        u64::from(w),
        u64::from(h),
        declared,
        env.limits,
    )?;
    if comps == 0 || u64::from(comps) > MAX_COMPONENTS {
        return Err(decode_err(
            CodecName::J2k,
            format!("JPEG 2000: {comps} components"),
        ));
    }
    let (fmt, channels) = match comps {
        1 | 2 => (PixelFormat::Gray8, 1),
        3 => (PixelFormat::Rgb8, 3),
        _ => (PixelFormat::Rgba8, 4),
    };
    let scale = match reduce {
        0 => Downscale::None,
        1 => Downscale::Half,
        2 => Downscale::Quarter,
        _ => Downscale::Eighth,
    };
    let levels = u8::try_from(reduce.min(3)).unwrap_or(3);
    let (rw, rh) = if levels == 0 {
        (w, h)
    } else {
        let grid = J2kDecoder::inspect_reference_grid(data).map_err(failed)?;
        let area = grid
            .reduced_area(Rect::full((w, h)), levels)
            .ok_or_else(|| decode_err(CodecName::J2k, "JPEG 2000: empty reduced image"))?;
        (area.w, area.h)
    };
    if rw == 0 || rh == 0 {
        return Err(decode_err(CodecName::J2k, "JPEG 2000: empty image"));
    }
    let stride = rw as usize * channels;
    let mut px = vec![0u8; stride * rh as usize];
    let mut pool = j2k::J2kScratchPool::new();
    let done = dec
        .decode_scaled_into(&mut pool, &mut px, stride, fmt, scale)
        .map_err(failed)?;
    if (done.decoded.w, done.decoded.h) != (rw, rh) {
        return Err(decode_err(
            CodecName::J2k,
            format!(
                "JPEG 2000: {}x{} decoded, {rw}x{rh} expected",
                done.decoded.w, done.decoded.h
            ),
        ));
    }
    if channels == 3 && !ycbcr {
        return Ok(Tile::vec(rw, rh, px));
    }
    let n = rw as usize * rh as usize * 3;
    let mut out = env.bufs.empty::<u8>(n);
    let t = &env.tables.jpeg2000;
    for p in px.chunks_exact(channels) {
        let v = if channels >= 3 {
            if ycbcr {
                t.rgb(i32::from(p[0]), p[1], p[2])
            } else {
                [p[0], p[1], p[2]]
            }
        } else {
            [p[0]; 3]
        };
        out.extend_from_slice(&v);
    }
    Ok(Tile::new(rw, rh, out))
}
