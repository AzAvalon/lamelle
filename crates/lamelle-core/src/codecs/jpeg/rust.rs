//! The JPEG decoder, lamelle-jpeg (pure Rust): libjpeg-turbo's pixels, byte for byte, at every
//! scale and precision, strict about scan data that ends early or is corrupt (where
//! libjpeg-turbo only warns). One decoder a thread, which keeps its memory from
//! one tile to the next.

use std::cell::RefCell;

use lamelle_jpeg::{
    Coding, ColorCoding, ColorTransform, DecodeOptions, Decoder, Header, Limits, PixelFormat,
    Rect as JpegRect,
};

use crate::core::{
    buf::PoolBuf,
    error::{CodecName, Error, Result, decode_err},
    source::JpegColor,
};

use super::{
    super::{
        check::check_frame,
        env::{Env, Grey, Tile},
        expand::{gray_to_rgb, wide_gray_to_rgb8},
    },
    decode::box_downscale,
};

thread_local! {
    static DECODER: RefCell<Decoder> = RefCell::new(Decoder::new());
}

fn failed(e: lamelle_jpeg::Error) -> Error {
    decode_err(CodecName::Jpeg, format!("JPEG: {e}"))
}

/// The header of `stream`, its frame checked against `declared` and the limits before anything
/// is allocated for it.
fn header(
    env: Env<'_>,
    d: &Decoder,
    stream: &[u8],
    declared: Option<(u32, u32)>,
) -> Result<Header> {
    let h = d.read_header(stream).map_err(failed)?;
    check_frame(
        CodecName::Jpeg,
        u64::from(h.width),
        u64::from(h.height),
        declared,
        env.limits,
    )?;
    Ok(h)
}

/// The options of a decode into `format`: the image's own limits (checked by [`header`]
/// already), and the components taken as `color` says of the stream of header `h`.
fn options(env: Env<'_>, h: &Header, format: PixelFormat, color: JpegColor) -> DecodeOptions {
    let transform = match color {
        JpegColor::Auto => ColorTransform::Auto,
        JpegColor::Rgb => ColorTransform::None,
        JpegColor::YCbCr => ColorTransform::YCbCr,
        JpegColor::RgbUnlessMarked if h.jfif || h.adobe_transform.is_some() => ColorTransform::Auto,
        JpegColor::RgbUnlessMarked => ColorTransform::None,
    };
    DecodeOptions::new(format)
        .with_color_transform(transform)
        .with_limits(Limits::default().with_max_pixels(env.limits.decode_pixels))
}

/// A complete stream of 8 bits a sample at most, at 1/`denom` scale (1, 2, 4 or 8) to RGB; sizes
/// round up like libjpeg's. `color` and `declared` as for [`decode`](super::decode).
pub(crate) fn decode_scaled(
    env: Env<'_>,
    stream: &[u8],
    denom: u32,
    color: JpegColor,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    DECODER.with_borrow_mut(|d| {
        let h = header(env, d, stream, declared)?;
        if h.coding == Coding::Lossless && denom > 1 {
            // libjpeg does not scale it: decoded whole, then box-averaged
            let (w, ht) = (h.width, h.height);
            let out = decode8(
                env,
                d,
                stream,
                &options(env, &h, PixelFormat::Rgb, color),
                w,
                ht,
                3,
            )?;
            return Ok(box_downscale(&Tile::new(w, ht, out), denom));
        }
        // 8 / denom eighths: 8, 4, 2, 1
        let eighths = u8::try_from(8 / denom.clamp(1, 8)).unwrap_or(8);
        let (w, ht) = h.scaled_size(eighths);
        let opts = options(env, &h, PixelFormat::Rgb, color).with_scale(eighths);
        let out = decode8(env, d, stream, &opts, w, ht, 3)?;
        Ok(Tile::new(w, ht, out))
    })
}

/// [`decode_scaled`] of `region` of the scaled frame only: the tile of the region cut to the
/// frame, with the scaled frame's size; `declared` as for [`decode_scaled`]. The decoder's crop
/// widens the region's left edge to a whole iMCU ([`Header::cropped_rect`]) and writes the whole
/// image's pixels there, its rows and height those of the region: the columns left of the region
/// are dropped in place, each row moved down the one buffer. `None` for a stream that does not
/// crop (lossless) or a region outside the frame: the caller decodes it whole.
pub(super) fn decode_scaled_region(
    env: Env<'_>,
    stream: &[u8],
    denom: u32,
    color: JpegColor,
    declared: Option<(u32, u32)>,
    (x, y, w, h): (u32, u32, u32, u32),
) -> Result<Option<(Tile, (u32, u32))>> {
    DECODER.with_borrow_mut(|d| {
        let hd = header(env, d, stream, declared)?;
        if hd.coding == Coding::Lossless {
            return Ok(None);
        }
        let eighths = u8::try_from(8 / denom.clamp(1, 8)).unwrap_or(8);
        let (fw, fh) = hd.scaled_size(eighths);
        let (x1, y1) = (x.saturating_add(w).min(fw), y.saturating_add(h).min(fh));
        if x >= x1 || y >= y1 {
            return Ok(None);
        }
        let (cw, ch) = (x1 - x, y1 - y);
        let Some(r) = hd.cropped_rect(eighths, JpegRect::new(x, y, cw, ch)) else {
            return Ok(None);
        };
        // the widening is to the left only: anything else, the decode is not cut here
        if r.y != y || r.height != ch || r.x > x || r.x + r.width != x1 {
            return Ok(None);
        }
        let opts = options(env, &hd, PixelFormat::Rgb, color)
            .with_scale(eighths)
            .with_crop(r.x, r.y, r.width, r.height);
        let mut out = decode8(env, d, stream, &opts, r.width, r.height, 3)?;
        let (wide, row, skip) = (
            r.width as usize * 3,
            cw as usize * 3,
            (x - r.x) as usize * 3,
        );
        if skip > 0 {
            // row `i` goes from `i * wide + skip` to `i * row`, never past where it was: in order,
            // no row is overwritten before it moved
            for i in 0..ch as usize {
                let from = i * wide + skip;
                out.copy_within(from..from + row, i * row);
            }
            out.truncate(row * ch as usize);
        }
        Ok(Some((Tile::new(cw, ch, out), (fw, fh))))
    })
}

/// A stream of one component of 8 bits as its samples: `None` for any other stream, of which
/// only the header was read.
pub(super) fn decode_grey(
    env: Env<'_>,
    stream: &[u8],
    declared: Option<(u32, u32)>,
) -> Result<Option<Grey>> {
    DECODER.with_borrow_mut(|d| {
        let h = header(env, d, stream, declared)?;
        if h.color != ColorCoding::Gray || h.is_wide() {
            return Ok(None);
        }
        let opts = options(env, &h, PixelFormat::Gray, JpegColor::Auto);
        let data = decode8(env, d, stream, &opts, h.width, h.height, 1)?;
        Ok(Some(Grey {
            width: h.width,
            height: h.height,
            data,
        }))
    })
}

/// `w` x `ht` pixels of `channels` bytes decoded into a buffer of the pool.
fn decode8(
    env: Env<'_>,
    d: &mut Decoder,
    stream: &[u8],
    opts: &DecodeOptions,
    w: u32,
    ht: u32,
    channels: usize,
) -> Result<PoolBuf<u8>> {
    let stride = w as usize * channels;
    let n = stride * ht as usize;
    // the decoder writes every row, or fails
    let mut out = env.bufs.for_overwrite::<u8>(n);
    d.decode_into(stream, opts, &mut out, stride)
        .map_err(failed)?;
    Ok(out)
}

/// A stream of any precision (`super::decode_deep`) to 8-bit RGB: a sample `v` of more than 8
/// bits becomes `v >> (bits - 8)` (at most 255), `bits` the smaller of `stored` and the stream's
/// precision. Grey is decoded as grey, then each sample repeated.
pub(super) fn decode_deep(
    env: Env<'_>,
    stream: &[u8],
    color: JpegColor,
    stored: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    DECODER.with_borrow_mut(|d| {
        let h = header(env, d, stream, declared)?;
        let (w, ht) = (h.width, h.height);
        let grey = h.color == ColorCoding::Gray;
        let (fmt, channels) = if grey {
            (PixelFormat::Gray, 1)
        } else {
            (PixelFormat::Rgb, 3)
        };
        let opts = options(env, &h, fmt, color);
        let n = w as usize * ht as usize;
        if !h.is_wide() {
            let px = decode8(env, d, stream, &opts, w, ht, channels)?;
            if !grey {
                return Ok(Tile::new(w, ht, px));
            }
            let mut out = env.bufs.for_overwrite::<u8>(n * 3);
            gray_to_rgb(&px, 0, &mut out);
            return Ok(Tile::new(w, ht, out));
        }
        // the samples take twice the bytes of the output: the same byte bound as 8-bit streams
        if (n as u64) > env.limits.decode_pixels / 2 {
            return Err(decode_err(
                CodecName::Jpeg,
                format!("{w}x{ht} pixels of {} bits", h.precision),
            ));
        }
        let stride = w as usize * channels;
        let mut wide = env.bufs.for_overwrite::<u16>(stride * ht as usize);
        d.decode_into_u16(stream, &opts, &mut wide, stride)
            .map_err(failed)?;
        let shift = stored.clamp(8, u32::from(h.precision)) - 8;
        if grey {
            let mut out = env.bufs.for_overwrite::<u8>(n * 3);
            wide_gray_to_rgb8(&wide, shift, &mut out);
            return Ok(Tile::new(w, ht, out));
        }
        let mut out = env.bufs.empty::<u8>(n * 3);
        out.extend(wide.iter().map(|&v| (v >> shift).min(255) as u8));
        Ok(Tile::new(w, ht, out))
    })
}
