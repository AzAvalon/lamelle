//! The JPEG 2000 decoder, lamelle-j2k (pure Rust): OpenJPEG's pixels within one level, reduced
//! resolutions by wavelet level as OpenJPEG decodes them. It decodes on the calling thread: the
//! executor decodes chunks in parallel. One decoder a thread: it keeps its working memory
//! between tiles.

use std::cell::RefCell;

use lamelle_j2k::{ColorConversion, Decoder, Limits, Region};

use crate::core::error::{CodecName, Error, Result, decode_err};

use super::{
    super::{
        check::check_frame,
        env::{Env, Tile},
        expand::gray_to_rgb,
        samples::drop_extra_samples,
    },
    codestream::MAX_COMPONENTS,
};

thread_local! {
    static DECODER: RefCell<Decoder> = RefCell::new(Decoder::new());
}

/// The working memory a decoder keeps for the next tile.
const RETAINED: u64 = 64 << 20;

fn failed(e: lamelle_j2k::Error) -> Error {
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
    decode_part(env, data, ycbcr, reduce, declared, None)
}

/// [`decode`] of `region` only, in full-resolution pixels (`lamelle_j2k::Region`): the decoder
/// reads and decodes only the code-blocks it needs. At a reduced resolution the picture covers
/// the reduced pixels the region touches; each pixel is the whole decode's.
pub(super) fn decode_part(
    env: Env<'_>,
    data: &[u8],
    ycbcr: bool,
    reduce: u32,
    declared: Option<(u32, u32)>,
    region: Option<Region>,
) -> Result<Tile> {
    let header = lamelle_j2k::read_header(data).map_err(failed)?;
    let comps = header.components;
    // what the decoder will allocate for, checked again on its own reading of the header
    check_frame(
        CodecName::J2k,
        u64::from(header.width),
        u64::from(header.height),
        declared,
        env.limits,
    )?;
    if comps == 0 || u64::from(comps) > MAX_COMPONENTS {
        return Err(decode_err(
            CodecName::J2k,
            format!("JPEG 2000: {comps} components"),
        ));
    }
    let channels = usize::from(comps);
    let reduce = u8::try_from(reduce).unwrap_or(u8::MAX);
    // the decoder converts the colour of three components as it writes them; four are
    // converted here, with their alpha left out
    let convert = ycbcr && comps == 3;
    DECODER.with_borrow_mut(|dec| {
        dec.set_limits(Limits {
            max_memory: env.limits.j2k_decoder_bytes.as_bytes(),
            max_retained: RETAINED,
            ..Limits::default()
        });
        dec.set_color_conversion(if convert {
            ColorConversion::YcbcrToRgb
        } else {
            ColorConversion::None
        });
        let size = dec.output_size(data, reduce, region).map_err(failed)?;
        let (rw, rh) = (size.width, size.height);
        if rw == 0 || rh == 0 {
            return Err(decode_err(CodecName::J2k, "JPEG 2000: empty image"));
        }
        let stride = rw as usize * channels;
        let mut px = vec![0u8; stride * rh as usize];
        let done = match region {
            None => dec.decode_into(data, reduce, &mut px, stride),
            Some(region) => dec.decode_region_into(data, reduce, region, &mut px, stride),
        }
        .map_err(failed)?;
        if (done.width, done.height) != (rw, rh) {
            return Err(decode_err(
                CodecName::J2k,
                format!(
                    "JPEG 2000: {}x{} decoded, {rw}x{rh} expected",
                    done.width, done.height
                ),
            ));
        }
        if channels == 3 {
            return Ok(Tile::vec(rw, rh, px));
        }
        let n = rw as usize * rh as usize * 3;
        // grey, and RGB with alpha or more, in the TIFF samples' loops
        if channels == 1 {
            let mut out = env.bufs.empty::<u8>(n);
            out.resize(n, 0);
            gray_to_rgb(&px, 0, &mut out);
            return Ok(Tile::new(rw, rh, out));
        }
        if channels >= 4 && !ycbcr {
            return Ok(Tile::vec(rw, rh, drop_extra_samples(&px, channels)));
        }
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
    })
}
