//! The TIFF sample codecs: LZW, deflate, PackBits, Zstandard or none, then predictor 2, 16-bit
//! samples, YCbCr data units and the photometric conversion to RGB. The layout types
//! ([`Samples`], [`Ycbcr`]) are in `core::source`, where `Codec::Samples` names them.

use crate::core::{
    buf::PoolBuf,
    cursor::to_usize,
    error::{CodecName, Feature, Result, decode_err, unsupported},
    limits::Limits,
    simd::{rgba8_to_rgb8, undo_predictor2_u8, undo_predictor2_u16},
    source::{Container, Samples, Ycbcr},
};

use super::{
    check::check_size,
    env::{Env, Tile},
    expand::gray_to_rgb,
    ycbcr::{TIFF_COEFFICIENTS, TIFF_REFERENCE, TiffYcbcr},
    zstandard,
};

impl Ycbcr {
    /// The values of absent tags.
    pub const DEFAULT: Ycbcr = Ycbcr {
        subsampling: [2, 2],
        coefficients: TIFF_COEFFICIENTS,
        reference: TIFF_REFERENCE,
    };

    /// Luma samples across and down per data unit, 1 for broken values (refused by
    /// [`Samples::check`]).
    fn unit(&self) -> (usize, usize) {
        let [h, v] = self.subsampling.map(|s| s.max(1) as usize);
        (h, v)
    }
}

/// Largest decompressed tile or strip, in bytes: an image of [`Limits::decode_pixels`] 16-bit
/// RGB pixels.
fn max_raw_bytes(limits: &Limits) -> u64 {
    limits.decode_pixels.saturating_mul(6)
}

/// A tile or strip decoding short is padded with zeros up to its size (a truncated file stays
/// readable), unless it decodes to less than 1/[`SHORT_RATIO`] of a size over [`SHORT_FLOOR`]:
/// then a few bytes declaring a huge strip would make every read allocate and fill hundreds of
/// MiB. No sample decodes short at all (114 files, 752 compressed strips and tiles).
const SHORT_RATIO: usize = 16;
const SHORT_FLOOR: usize = 1 << 20;

fn check_short(compression: u16, got: usize, len: usize, width: u32, height: u32) -> Result<()> {
    if len <= SHORT_FLOOR || got >= len / SHORT_RATIO {
        return Ok(());
    }
    let codec = match compression {
        5 => CodecName::Lzw,
        32773 => CodecName::PackBits,
        50000 => CodecName::Zstd,
        _ => CodecName::Deflate,
    };
    Err(decode_err(
        codec,
        format!(
            "{width}x{height} pixels decode to {got} of their {len} bytes: refused, not padded"
        ),
    ))
}

/// Most samples a pixel: slides store 1, 3 or 4, multiplexed images a few dozen. A tile decodes
/// every sample to keep three, and the tag goes up to 65535: a tile of 16 x 16 pixels would then
/// decode to 33 MB.
const MAX_PER_PIXEL: u16 = 64;

/// The TIFF compressions [`decode_tiff_samples`] reads.
pub(crate) const SAMPLE_COMPRESSIONS: [u16; 6] = [1, 5, 8, 32946, 32773, 50000];

impl Samples {
    /// Fails on the layouts [`decode_tiff_samples`] does not turn into RGB.
    pub fn check(&self) -> Result<()> {
        // CMYK, palette, CIELab samples would read as RGB or grey
        if self.photometric > 2 && self.photometric != 6 {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples(format!("photometric {} samples", self.photometric).into()),
            ));
        }
        if self.bits != 8 && self.bits != 16 {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples(format!("{} bits per sample", self.bits).into()),
            ));
        }
        // the floating-point predictor: libtiff refuses it on integer samples too
        if self.predictor == 3 {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples("floating-point predictor".into()),
            ));
        }
        if self.per_pixel == 2 || self.per_pixel == 0 || self.per_pixel > MAX_PER_PIXEL {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples(format!("{} samples per pixel", self.per_pixel).into()),
            ));
        }
        if self.photometric == 6 {
            self.check_ycbcr()?;
        }
        Ok(())
    }

    fn check_ycbcr(&self) -> Result<()> {
        let y = &self.ycbcr;
        if self.bits != 8 {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples(format!("YCbCr with {}-bit samples", self.bits).into()),
            ));
        }
        if self.per_pixel != 3 {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples(format!("YCbCr with {} samples per pixel", self.per_pixel).into()),
            ));
        }
        if !y.subsampling.iter().all(|s| matches!(s, 1 | 2 | 4)) {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples(format!("YCbCr subsampling {:?}", y.subsampling).into()),
            ));
        }
        // libtiff differences subsampled units in rows of the tile width x 3 bytes for tiles,
        // of a unit row / V for strips: no layout to follow
        if self.predictor == 2 && y.subsampling != [1, 1] {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples("predictor 2 with subsampled YCbCr".into()),
            ));
        }
        let [lr, lg, lb] = y.coefficients;
        if ![lr, lg, lb].iter().all(|c| c.is_finite()) || lg <= 0.0 {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples(format!("YCbCr coefficients {:?}", y.coefficients).into()),
            ));
        }
        if !y
            .reference
            .iter()
            .all(|v| v.is_finite() && v.abs() <= 65535.0)
        {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples(format!("ReferenceBlackWhite {:?}", y.reference).into()),
            ));
        }
        Ok(())
    }

    /// Bytes of a decoded `width x height` tile or strip (in `u64`: past `usize` on 32-bit
    /// targets, for tiles refused as too large).
    fn decoded_len(&self, width: u64, height: u64) -> u64 {
        if self.photometric == 6 {
            let (h, v) = self.ycbcr.unit();
            let (h, v) = (h as u64, v as u64);
            width.div_ceil(h) * height.div_ceil(v) * (h * v + 2)
        } else {
            width * height * u64::from(self.per_pixel) * (u64::from(self.bits) / 8).max(1)
        }
    }
}

/// LZW (5), deflate (8, 32946), PackBits (32773), Zstandard (50000) or uncompressed (1) data
/// to RGB.
pub(crate) fn decode_tiff_samples(
    env: Env<'_>,
    compression: u16,
    data: &[u8],
    width: u32,
    height: u32,
    s: Samples,
) -> Result<Tile> {
    check_size(
        CodecName::Deflate,
        u64::from(width),
        u64::from(height),
        env.limits,
    )?;
    s.check()?;
    // the samples before the conversion to RGB: 16-bit samples, extra samples or YCbCr padding
    // make them larger than the tile
    let max_raw = max_raw_bytes(env.limits);
    let raw_len = Some(s.decoded_len(u64::from(width), u64::from(height)))
        .filter(|&n| n <= max_raw)
        .ok_or_else(|| {
            decode_err(
                CodecName::Deflate,
                format!(
                    "{width}x{height} pixels of {} {}-bit samples, more than {max_raw} bytes",
                    s.per_pixel, s.bits
                ),
            )
        })?;
    let raw_len = to_usize(raw_len)?;
    // every decoder stops at the tile's bytes: a compressed stream cannot grow past them
    let raw = match compression {
        1 => env.bufs.pixels_from(&data[..data.len().min(raw_len)]),
        5 => PoolBuf::detached(lzw(data, raw_len)?),
        8 | 32946 => PoolBuf::detached(
            inflate(data, raw_len).map_err(|e| decode_err(CodecName::Deflate, e))?,
        ),
        32773 => PoolBuf::detached(packbits(data, raw_len)),
        50000 => PoolBuf::detached(zstandard::prefix(data, raw_len)?),
        c => {
            return Err(unsupported(
                Container::Tiff,
                Feature::Compression(format!("compression {c}").into()),
            ));
        }
    };
    check_short(compression, raw.len(), raw_len, width, height)?;
    // no pixel: no row for the conversion's row loops (a chunk of 0 bytes panics)
    if width == 0 || height == 0 {
        return Ok(Tile::vec(width, height, Vec::new()));
    }
    to_rgb(env, raw, raw_len, width, height, s)
}

/// Zlib (TIFF deflate) into at most `cap` bytes: the stream decodes straight into a buffer of the
/// tile's size, which is a pass faster than reading it through `Read` and growing a `Vec`. A
/// stream longer than `cap` is cut there; one that ends in `cap` bytes or fewer gives what it
/// holds, for the caller's size check; one whose input stops before its end is refused.
fn inflate(data: &[u8], cap: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind};
    let mut out = vec![0u8; cap];
    let mut dec = flate2::Decompress::new(true);
    let status = dec
        .decompress(data, &mut out, flate2::FlushDecompress::Finish)
        .map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
    let got = usize::try_from(dec.total_out()).unwrap_or(cap).min(cap);
    if status != flate2::Status::StreamEnd && got < cap {
        return Err(Error::from(ErrorKind::UnexpectedEof));
    }
    out.truncate(got);
    Ok(out)
}

/// TIFF LZW into at most `cap` bytes. Old-style LZW (libtiff before 5.0: codes LSB first, the
/// code width growing one code later, as GIF) is told as libtiff tells it: its first code,
/// the 9-bit clear code 256 LSB first, makes the stream start `00` then an odd byte.
fn lzw(data: &[u8], cap: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; cap];
    let mut dec = match data {
        [0, b, ..] if b & 1 == 1 => weezl::decode::Decoder::new(weezl::BitOrder::Lsb, 8),
        _ => weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8),
    };
    let (mut read, mut written) = (0, 0);
    while written < cap {
        let r = dec.decode_bytes(&data[read..], &mut out[written..]);
        read += r.consumed_in;
        written += r.consumed_out;
        match r.status {
            Ok(weezl::LzwStatus::Ok) if r.consumed_in + r.consumed_out > 0 => {}
            // the end code, or the end of the data (some writers omit the end code)
            Ok(_) => break,
            // what was decoded before a damaged code, if it is the whole tile
            Err(e) if written < cap => return Err(decode_err(CodecName::Lzw, format!("{e:?}"))),
            Err(_) => break,
        }
    }
    out.truncate(written);
    Ok(out)
}

/// PackBits (TIFF 32773, the segments of DICOM RLE) into at most `cap` bytes.
pub(crate) fn packbits(mut d: &[u8], cap: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(cap);
    while let Some((&n, rest)) = d.split_first() {
        if out.len() >= cap {
            break;
        }
        d = rest;
        let n = n as i8;
        if n >= 0 {
            let k = (n as usize + 1).min(d.len()).min(cap - out.len());
            out.extend_from_slice(&d[..k]);
            d = &d[k..];
        } else if n != -128
            && let Some((&b, rest)) = d.split_first()
        {
            let k = ((1 - n as isize) as usize).min(cap - out.len());
            out.resize(out.len() + k, b);
            d = rest;
        }
    }
    out
}

/// The RGB pixels of `raw`, padded or cut to `raw_len`, the samples' decoded length.
fn to_rgb(
    env: Env<'_>,
    mut raw: PoolBuf<u8>,
    raw_len: usize,
    width: u32,
    height: u32,
    s: Samples,
) -> Result<Tile> {
    let spp = s.per_pixel as usize;
    let (w, h) = (width as usize, height as usize);
    raw.resize(raw_len, 0);
    if s.photometric == 6 {
        s.check_ycbcr()?;
    }
    if s.bits == 16 {
        raw = PoolBuf::detached(to_8_bits(&raw, w * spp, s));
    }
    if s.predictor == 2 && s.bits == 8 {
        // YCbCr: not subsampled, so laid out as RGB
        for row in raw.chunks_exact_mut(w * spp) {
            undo_predictor2_u8(row, spp);
        }
    }
    if s.photometric == 6 {
        let rgb = ycbcr_to_rgb(env, &raw, w, h, s.ycbcr);
        return Ok(Tile::vec(width, height, rgb));
    }
    let data = match spp {
        3 => raw,
        1 => {
            let flip = if s.photometric == 0 { 255 } else { 0 };
            let mut out = vec![0u8; raw.len() * 3];
            gray_to_rgb(&raw, flip, &mut out);
            PoolBuf::detached(out)
        }
        n if n >= 4 => PoolBuf::detached(drop_extra_samples(&raw, n)),
        n => {
            return Err(unsupported(
                Container::Tiff,
                Feature::Samples(format!("{n} samples per pixel").into()),
            ));
        }
    };
    Ok(Tile::new(width, height, data))
}

/// The first three of every `n` (4 or more) samples: RGB of RGBA and of what follows it.
pub(super) fn drop_extra_samples(raw: &[u8], n: usize) -> Vec<u8> {
    let mut out = vec![0u8; raw.len() / n * 3];
    if n == 4 {
        rgba8_to_rgb8(raw, &mut out);
    } else {
        for (o, p) in out
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(raw.chunks_exact(n))
        {
            o.copy_from_slice(&p[..3]);
        }
    }
    out
}

/// 16-bit samples (rows of `row_len` samples) to 8 bits as libtiff's `TIFFReadRGBATile`, which
/// OpenSlide reads these images with: RGB rounds, `(v + 128) / 257`; grey keeps the high byte,
/// `v >> 8`. Predictor 2 is undone on the 16-bit values first.
fn to_8_bits(raw: &[u8], row_len: usize, s: Samples) -> Vec<u8> {
    let spp = s.per_pixel as usize;
    let rows = raw.chunks_exact(row_len * 2);
    let mut out = vec![0u8; rows.len() * row_len];
    let rgb = s.photometric == 2;
    let mut row = vec![0u16; row_len];
    for (bytes, o) in rows.zip(out.chunks_exact_mut(row_len)) {
        let words = bytes.as_chunks::<2>().0;
        if s.predictor != 2 {
            match (s.big_endian, rgb) {
                (false, false) => narrow_row(words, o, u16::from_le_bytes, |v| (v >> 8) as u8),
                (false, true) => narrow_row(words, o, u16::from_le_bytes, round_to_8),
                (true, false) => narrow_row(words, o, u16::from_be_bytes, |v| (v >> 8) as u8),
                (true, true) => narrow_row(words, o, u16::from_be_bytes, round_to_8),
            }
            continue;
        }
        for (v, &b) in row.iter_mut().zip(words) {
            *v = if s.big_endian {
                u16::from_be_bytes(b)
            } else {
                u16::from_le_bytes(b)
            };
        }
        undo_predictor2_u16(&mut row, spp);
        for (o, &v) in o.iter_mut().zip(&row) {
            *o = if rgb { round_to_8(v) } else { (v >> 8) as u8 };
        }
    }
    out
}

/// A row of 16-bit samples read with `load`, each reduced to 8 bits by `reduce`.
#[inline(always)]
fn narrow_row(
    words: &[[u8; 2]],
    out: &mut [u8],
    load: impl Fn([u8; 2]) -> u16,
    reduce: impl Fn(u16) -> u8,
) {
    for (o, &b) in out.iter_mut().zip(words) {
        *o = reduce(load(b));
    }
}

/// `(v + 128) / 257` in 16 bits: with `x = v + 128`, `x / 257` is `(x - (x >> 8)) >> 8`, and
/// past 65407 (where `x` leaves 16 bits) the quotient is 255, which the saturated `x` (65535)
/// gives too. Tested for all 65536 values. In 16-bit lanes the loop takes 16 samples a 256-bit
/// vector without a multiplication: a 32-bit multiply took the big-endian loop on x86-64 (its
/// byte swap then a widening) past the former two-pass one.
#[inline(always)]
fn round_to_8(v: u16) -> u8 {
    let x = v.saturating_add(128);
    ((x - (x >> 8)) >> 8) as u8
}

/// YCbCr data units to RGB: each unit's chroma covers its `H x V` pixels; the padding of units
/// crossing the right or bottom edge is dropped.
fn ycbcr_to_rgb(env: Env<'_>, raw: &[u8], w: usize, h: usize, y: Ycbcr) -> Vec<u8> {
    let t = TiffYcbcr::of(&env.tables.tiff, y.coefficients, y.reference);
    let (uh, uv) = y.unit();
    let n = uh * uv;
    let across = w.div_ceil(uh);
    let mut out = vec![0u8; w * h * 3];
    for (i, unit) in raw.chunks_exact(n + 2).enumerate() {
        let (x0, y0) = (i % across * uh, i / across * uv);
        let (cb, cr) = (unit[n], unit[n + 1]);
        for (dy, luma) in unit[..n].chunks_exact(uh).enumerate().take(h - y0) {
            let o = ((y0 + dy) * w + x0) * 3;
            for (px, &l) in out[o..]
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(luma)
                .take(w - x0)
            {
                *px = t.rgb(l, cb, cr);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::codecs::{
        env::{TestEnv, TestTile},
        expand::best_us,
        ycbcr::Tables,
    };

    fn old_to_8_bits(raw: &[u8], row_len: usize, s: Samples) -> Vec<u8> {
        let spp = s.per_pixel as usize;
        let mut out = Vec::with_capacity(raw.len() / 2);
        let mut row = vec![0u16; row_len];
        for bytes in raw.chunks_exact(row_len * 2) {
            for (v, &b) in row.iter_mut().zip(bytes.as_chunks::<2>().0) {
                *v = if s.big_endian {
                    u16::from_be_bytes(b)
                } else {
                    u16::from_le_bytes(b)
                };
            }
            if s.predictor == 2 {
                for i in spp..row_len {
                    row[i] = row[i].wrapping_add(row[i - spp]);
                }
            }
            if s.photometric == 2 {
                out.extend(row.iter().map(|&v| ((u32::from(v) + 128) / 257) as u8));
            } else {
                out.extend(row.iter().map(|&v| (v >> 8) as u8));
            }
        }
        out
    }

    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x2545_f491u32;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 8) as u8
            })
            .collect()
    }

    /// The 16-bit form is the division for all 65536 samples.
    #[test]
    fn round_to_8_is_exact() {
        for v in 0..=u16::MAX {
            assert_eq!(u32::from(round_to_8(v)), (u32::from(v) + 128) / 257, "{v}");
        }
    }

    /// Rows of every width up to 64 and odd ones, both byte orders, grey and RGB, with and
    /// without the predictor, a trailing partial row: the former loop's bytes.
    #[test]
    fn to_8_bits_matches_the_former_loop() {
        let raw = noise(64 * 3 * 2 * 3 + 5);
        for row_len in (1..=64).chain([127, 255, 301]) {
            for (big_endian, photometric, predictor, per_pixel) in [
                (false, 2, 1, 3),
                (true, 2, 1, 3),
                (false, 1, 1, 1),
                (true, 0, 1, 1),
                (false, 2, 2, 3),
                (true, 1, 2, 1),
            ] {
                let s = Samples {
                    big_endian,
                    photometric,
                    predictor,
                    per_pixel,
                    bits: 16,
                    ..RGB
                };
                let n = (raw.len() / 2 / row_len * row_len * 2 + 3).min(raw.len());
                let n = n.min(row_len * 2 * 7 + 1);
                assert_eq!(
                    to_8_bits(&raw[..n], row_len, s),
                    old_to_8_bits(&raw[..n], row_len, s),
                    "row {row_len} {big_endian} {photometric} {predictor}"
                );
            }
        }
        // the extremes, around the saturation (65407 + 128 = 65535) too, in both byte orders
        let edges = [
            0u16, 1, 127, 128, 129, 255, 256, 32767, 32768, 65406, 65407, 65408, 65534, 65535,
        ];
        for big_endian in [false, true] {
            let edge: Vec<u8> = edges
                .iter()
                .flat_map(|v| {
                    if big_endian {
                        v.to_be_bytes()
                    } else {
                        v.to_le_bytes()
                    }
                })
                .collect();
            for photometric in [1, 2] {
                let s = Samples {
                    photometric,
                    big_endian,
                    ..RGB
                };
                let n = edges.len();
                assert_eq!(to_8_bits(&edge, n, s), old_to_8_bits(&edge, n, s));
            }
        }
    }

    /// Grey expanded, and the alpha (or extra samples) dropped, for pixel counts 0 to 64.
    #[test]
    fn drop_extra_samples_matches_chunks() {
        let raw = noise(70 * 7);
        for n in 4..=7 {
            for px in (0..=64).chain([127, 255]) {
                let r = &raw[..(px * n + 2).min(raw.len())];
                let want: Vec<u8> = r.chunks_exact(n).flat_map(|p| p[..3].to_vec()).collect();
                assert_eq!(drop_extra_samples(r, n), want, "{px} pixels of {n}");
            }
        }
    }

    /// The old loops against the new on a 512 x 512 tile. Run, not asserted.
    #[test]
    #[ignore = "timing"]
    fn timing() {
        let n = 512 * 512;
        let raw = noise(n * 6);
        for (name, big_endian, photometric, per_pixel) in [
            ("16-bit rgb LE", false, 2u16, 3u16),
            ("16-bit rgb BE", true, 2, 3),
            ("16-bit grey LE", false, 1, 1),
        ] {
            let s = Samples {
                big_endian,
                photometric,
                per_pixel,
                bits: 16,
                ..RGB
            };
            let r = &raw[..n * 2 * usize::from(per_pixel)];
            let row = 512 * usize::from(per_pixel);
            let t = best_us(|| {
                std::hint::black_box(old_to_8_bits(std::hint::black_box(r), row, s));
            });
            let u = best_us(|| {
                std::hint::black_box(to_8_bits(std::hint::black_box(r), row, s));
            });
            println!("{name} old {t:.1} new {u:.1} us");
        }
        let r = &raw[..n * 4];
        let t = best_us(|| {
            let mut out = Vec::with_capacity(n * 3);
            for p in std::hint::black_box(r).as_chunks::<4>().0 {
                out.extend_from_slice(&p[..3]);
            }
            std::hint::black_box(out);
        });
        let u = best_us(|| {
            std::hint::black_box(drop_extra_samples(std::hint::black_box(r), 4));
        });
        println!("drop alpha old {t:.1} new {u:.1} us");
    }

    /// The decode with the codec tests' arguments, on buffers and limits of its own.
    fn decode_tiff_samples(
        compression: u16,
        data: &[u8],
        width: u32,
        height: u32,
        s: Samples,
    ) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode_tiff_samples(t.env(), compression, data, width, height, s).map(TestTile::from)
    }

    const RGB: Samples = Samples {
        per_pixel: 3,
        bits: 8,
        predictor: 1,
        photometric: 2,
        ycbcr: Ycbcr::DEFAULT,
        big_endian: false,
    };

    const YCBCR: Samples = Samples {
        photometric: 6,
        ..RGB
    };

    fn ycbcr(subsampling: [u16; 2]) -> Samples {
        Samples {
            ycbcr: Ycbcr {
                subsampling,
                ..Ycbcr::DEFAULT
            },
            ..YCBCR
        }
    }

    fn rgb_ramp(w: u32, h: u32) -> Vec<u8> {
        (0..w * h * 3).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[rstest::rstest]
    #[case::bits_64(Samples { bits: 64, ..RGB }, "64 bits per sample")]
    #[case::bits_12(Samples { bits: 12, ..RGB }, "12 bits per sample")]
    #[case::bits_32_grey(Samples { bits: 32, per_pixel: 1, ..RGB }, "32 bits per sample")]
    #[case::bits_0(Samples { bits: 0, ..RGB }, "0 bits per sample")]
    #[case::bits_1(Samples { bits: 1, per_pixel: 1, ..RGB }, "1 bits per sample")]
    #[case::two_samples(Samples { per_pixel: 2, ..RGB }, "2 samples per pixel")]
    #[case::two_16_bit(Samples { bits: 16, per_pixel: 2, ..RGB }, "2 samples per pixel")]
    #[case::no_samples(Samples { per_pixel: 0, ..RGB }, "0 samples per pixel")]
    #[case::too_many_samples(Samples { per_pixel: 65, ..RGB }, "65 samples per pixel")]
    #[case::samples_max(Samples { bits: 16, per_pixel: u16::MAX, ..RGB }, "65535 samples per pixel")]
    #[case::palette(Samples { photometric: 3, ..RGB }, "photometric 3 samples")]
    #[case::cmyk(Samples { photometric: 5, per_pixel: 4, ..RGB }, "photometric 5 samples")]
    #[case::cielab(Samples { photometric: 8, ..RGB }, "photometric 8 samples")]
    #[case::photometric_max(Samples { photometric: u16::MAX, ..RGB }, "photometric 65535 samples")]
    #[case::float_predictor(Samples { predictor: 3, ..RGB }, "floating-point predictor")]
    #[case::ycbcr_16(Samples { bits: 16, ..YCBCR }, "YCbCr with 16-bit samples")]
    #[case::ycbcr_grey(Samples { per_pixel: 1, ..YCBCR }, "YCbCr with 1 samples per pixel")]
    #[case::ycbcr_4(Samples { per_pixel: 4, ..YCBCR }, "YCbCr with 4 samples per pixel")]
    #[case::ycbcr_3x1(ycbcr([3, 1]), "YCbCr subsampling [3, 1]")]
    #[case::ycbcr_0(ycbcr([0, 2]), "YCbCr subsampling [0, 2]")]
    #[case::ycbcr_8(ycbcr([2, 8]), "YCbCr subsampling [2, 8]")]
    #[case::ycbcr_predictor(Samples { predictor: 2, ..ycbcr([2, 1]) }, "predictor 2 with subsampled YCbCr")]
    #[case::luma_green_0(Samples { ycbcr: Ycbcr { coefficients: [0.299, 0.0, 0.114], ..Ycbcr::DEFAULT }, ..YCBCR }, "YCbCr coefficients [0.299, 0.0, 0.114]")]
    #[case::luma_green_negative(Samples { ycbcr: Ycbcr { coefficients: [0.299, -0.5, 0.114], ..Ycbcr::DEFAULT }, ..YCBCR }, "YCbCr coefficients [0.299, -0.5, 0.114]")]
    #[case::luma_nan(Samples { ycbcr: Ycbcr { coefficients: [f32::NAN, 0.587, 0.114], ..Ycbcr::DEFAULT }, ..YCBCR }, "YCbCr coefficients [NaN, 0.587, 0.114]")]
    #[case::luma_inf(Samples { ycbcr: Ycbcr { coefficients: [0.299, 0.587, f32::INFINITY], ..Ycbcr::DEFAULT }, ..YCBCR }, "YCbCr coefficients [0.299, 0.587, inf]")]
    #[case::reference_past(Samples { ycbcr: Ycbcr { reference: [0.0, 65536.0, 128.0, 255.0, 128.0, 255.0], ..Ycbcr::DEFAULT }, ..YCBCR }, "ReferenceBlackWhite [0.0, 65536.0, 128.0, 255.0, 128.0, 255.0]")]
    #[case::reference_nan(Samples { ycbcr: Ycbcr { reference: [0.0, 255.0, f32::NAN, 255.0, 128.0, 255.0], ..Ycbcr::DEFAULT }, ..YCBCR }, "ReferenceBlackWhite [0.0, 255.0, NaN, 255.0, 128.0, 255.0]")]
    #[case::reference_neg_inf(Samples { ycbcr: Ycbcr { reference: [f32::NEG_INFINITY, 255.0, 128.0, 255.0, 128.0, 255.0], ..Ycbcr::DEFAULT }, ..YCBCR }, "ReferenceBlackWhite [-inf, 255.0, 128.0, 255.0, 128.0, 255.0]")]
    fn check_refuses_what_to_rgb_cannot_convert(#[case] s: Samples, #[case] what: &str) {
        match s.check() {
            Err(
                e @ crate::core::error::Error::Unsupported {
                    container: Container::Tiff,
                    ..
                },
            ) => {
                assert_eq!(e.to_string(), format!("TIFF: unsupported {what}"))
            }
            other => panic!("{other:?}"),
        }
        // refused by the decode too, before anything is decoded
        assert!(matches!(
            decode_tiff_samples(1, &[0; 64], 2, 2, s),
            Err(crate::core::error::Error::Unsupported { .. })
        ));
    }

    #[rstest::rstest]
    #[case::rgb(RGB)]
    #[case::grey(Samples { per_pixel: 1, ..RGB })]
    #[case::white_is_zero(Samples { per_pixel: 1, photometric: 0, ..RGB })]
    #[case::rgba_16(Samples { per_pixel: 4, bits: 16, ..RGB })]
    #[case::many_samples(Samples { per_pixel: 64, ..RGB })]
    #[case::predictor_2(Samples { predictor: 2, ..RGB })]
    #[case::predictor_0(Samples { predictor: 0, ..RGB })]
    #[case::ycbcr_422(ycbcr([2, 1]))]
    #[case::ycbcr_4x4(ycbcr([4, 4]))]
    #[case::ycbcr_predictor_unsubsampled(Samples { predictor: 2, ..ycbcr([1, 1]) })]
    #[case::reference_at_the_bound(Samples { ycbcr: Ycbcr { reference: [-65535.0, 65535.0, 128.0, 255.0, 128.0, 255.0], ..Ycbcr::DEFAULT }, ..YCBCR })]
    #[case::luma_green_tiny(Samples { ycbcr: Ycbcr { coefficients: [0.0, f32::MIN_POSITIVE, 0.0], ..Ycbcr::DEFAULT }, ..YCBCR })]
    fn check_accepts_what_to_rgb_converts(#[case] s: Samples) {
        assert!(s.check().is_ok(), "{s:?}");
        let t = decode_tiff_samples(1, &[0x40; 64], 1, 1, s).unwrap();
        assert_eq!((t.width, t.height, t.data.len()), (1, 1, 3));
    }

    /// Bytes before the conversion to RGB: whole YCbCr data units (H x V luma, Cb, Cr) padded
    /// past the edges, 2 bytes a 16-bit sample.
    #[rstest::rstest]
    #[case::rgb(RGB, 5, 3, 45)]
    #[case::rgb16(Samples { bits: 16, ..RGB }, 5, 3, 90)]
    #[case::grey(Samples { per_pixel: 1, ..RGB }, 7, 1, 7)]
    #[case::rgba(Samples { per_pixel: 4, ..RGB }, 2, 2, 16)]
    #[case::one_bit_counts_a_byte(Samples { bits: 1, ..RGB }, 2, 2, 12)]
    #[case::ycbcr_420(ycbcr([2, 2]), 3, 3, 24)]
    #[case::ycbcr_420_even(ycbcr([2, 2]), 4, 4, 24)]
    #[case::ycbcr_422(ycbcr([2, 1]), 5, 1, 12)]
    #[case::ycbcr_444(ycbcr([1, 1]), 5, 3, 45)]
    #[case::ycbcr_4x2(ycbcr([4, 2]), 5, 1, 20)]
    #[case::ycbcr_broken_is_1(ycbcr([0, 0]), 2, 2, 12)]
    #[case::ycbcr_1x1_pixel(ycbcr([4, 4]), 1, 1, 18)]
    #[case::empty(RGB, 0, 9, 0)]
    #[case::ycbcr_empty(ycbcr([2, 2]), 0, 9, 0)]
    #[case::u32_side(Samples { bits: 16, per_pixel: 4, ..RGB }, u32::MAX, 1, u64::from(u32::MAX) * 8)]
    fn decoded_lengths(#[case] s: Samples, #[case] w: u32, #[case] h: u32, #[case] want: u64) {
        assert_eq!(s.decoded_len(u64::from(w), u64::from(h)), want);
    }

    #[rstest::rstest]
    #[case::empty(&[], 100, &[])]
    #[case::noop(&[0x80], 100, &[])]
    #[case::noop_then_literal(&[0x80, 0x00, 5], 100, &[5])]
    #[case::literal_cut(&[2, 1, 2], 100, &[1, 2])]
    #[case::literal_128(&[[0x7f].as_slice(), &[3; 128]].concat(), 200, &[3; 128])]
    #[case::run_2(&[0xff, 9], 100, &[9, 9])]
    #[case::run_128(&[0x81, 7], 200, &[7; 128])]
    #[case::run_without_byte(&[0xff], 100, &[])]
    #[case::run_to_cap(&[0x81, 7], 5, &[7; 5])]
    #[case::literal_to_cap(&[3, 1, 2, 3, 4], 2, &[1, 2])]
    #[case::cap_0(&[0, 1, 0xff, 2], 0, &[])]
    #[case::stops_at_cap(&[0, 1, 0, 2, 0, 3], 2, &[1, 2])]
    #[case::noop_between_runs(&[0xfe, 1, 0x80, 0xfe, 2], 100, &[1, 1, 1, 2, 2, 2])]
    fn packbits_edges(#[case] packed: &[u8], #[case] cap: usize, #[case] want: &[u8]) {
        let got = packbits(packed, cap);
        assert_eq!(got, want);
        assert!(got.len() <= cap);
    }

    #[test]
    fn uncompressed_rgb_passes_through() {
        let d = rgb_ramp(5, 3);
        assert_eq!(decode_tiff_samples(1, &d, 5, 3, RGB).unwrap().data, d);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "zlib-rs 0.6.8's compressor (test data) is undefined behaviour under Miri (Stacked and Tree Borrows)"
    )]
    fn lzw_and_deflate_round_trip() {
        let d = rgb_ramp(64, 16);
        let lzw = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
            .encode(&d)
            .unwrap();
        assert_eq!(decode_tiff_samples(5, &lzw, 64, 16, RGB).unwrap().data, d);
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&d).unwrap();
        let z = z.finish().unwrap();
        assert_eq!(decode_tiff_samples(8, &z, 64, 16, RGB).unwrap().data, d);
        assert_eq!(decode_tiff_samples(32946, &z, 64, 16, RGB).unwrap().data, d);
        let zs = zstd::bulk::compress(&d, 3).unwrap();
        assert_eq!(
            decode_tiff_samples(50000, &zs, 64, 16, RGB).unwrap().data,
            d
        );
        assert!(decode_tiff_samples(50000, &zs[..zs.len() / 2], 64, 16, RGB).is_err());
    }

    /// A deflate stream longer than the tile is cut at its bytes, one cut short in its input or
    /// corrupt is refused (a complete one that holds fewer bytes is padded, as every codec's).
    #[test]
    #[cfg_attr(
        miri,
        ignore = "zlib-rs 0.6.8's compressor (test data) is undefined behaviour under Miri (Stacked and Tree Borrows)"
    )]
    fn deflate_streams_past_short_or_damaged() {
        let deflate = |d: &[u8]| {
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            z.write_all(d).unwrap();
            z.finish().unwrap()
        };
        let d = rgb_ramp(64, 16);
        // a stream of twice the tile: the tile's bytes come out, the rest is dropped
        let long = rgb_ramp(64, 32);
        let t = decode_tiff_samples(8, &deflate(&long), 64, 16, RGB).unwrap();
        assert_eq!(t.data, &long[..d.len()]);
        // cut short: not the tile's bytes
        let z = deflate(&d);
        assert!(decode_tiff_samples(8, &z[..z.len() / 2], 64, 16, RGB).is_err());
        // damaged in the middle of the data
        let mut bad = z.clone();
        let m = bad.len() / 2;
        bad[m] ^= 0xff;
        assert!(decode_tiff_samples(8, &bad, 64, 16, RGB).map_or(true, |t| t.data != d));
        assert!(decode_tiff_samples(8, &[], 64, 16, RGB).is_err());
    }

    /// A zstd frame streamed without its size, as libtiff writes them: its window (4 MiB at
    /// level 9) is far larger than the tile, and it decodes.
    #[test]
    #[cfg_attr(miri, ignore = "zstd is C: Miri cannot call it")]
    fn zstd_frames_with_large_windows_decode() {
        let d = rgb_ramp(256, 256);
        let mut e = zstd::stream::write::Encoder::new(Vec::new(), 9).unwrap();
        e.write_all(&d).unwrap();
        let zs = e.finish().unwrap();
        assert!(matches!(
            zstd::zstd_safe::get_frame_content_size(&zs),
            Ok(None)
        ));
        let t = decode_tiff_samples(50000, &zs, 256, 256, RGB).unwrap();
        assert_eq!(t.data, d);
    }

    /// A stream longer than the tile is cut at its bytes; with a window larger than twice the
    /// tile, it is refused (a streaming decoder would allocate the window).
    #[test]
    #[cfg_attr(miri, ignore = "zstd is C: Miri cannot call it")]
    fn zstd_streams_past_the_tile() {
        let d = rgb_ramp(64, 32);
        let frame = |window_log| {
            let mut e = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
            e.window_log(window_log).unwrap();
            e.write_all(&d).unwrap();
            e.finish().unwrap()
        };
        let t = decode_tiff_samples(50000, &frame(10), 64, 16, RGB).unwrap();
        assert_eq!(t.data, d[..64 * 16 * 3]);
        assert!(decode_tiff_samples(50000, &frame(24), 64, 16, RGB).is_err());
    }

    /// Old-style LZW, past the switches to 10 and 11-bit codes, and bounded as the other.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (large inputs)")]
    fn old_style_lzw() {
        let d = rgb_ramp(256, 64);
        let lzw_old = weezl::encode::Encoder::new(weezl::BitOrder::Lsb, 8)
            .encode(&d)
            .unwrap();
        assert_eq!(lzw_old[..2], [0, 1]);
        assert_eq!(
            decode_tiff_samples(5, &lzw_old, 256, 64, RGB).unwrap().data,
            d
        );
        assert_eq!(lzw(&lzw_old, 1000).unwrap().len(), 1000);
    }

    /// Compressed streams expanding far past the tile (a few KiB for 16 MiB) stop at the tile's
    /// bytes instead of growing.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (large inputs)")]
    fn bombs_stop_at_the_tile() {
        let zeros = vec![0u8; 16 << 20];
        let lz = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
            .encode(&zeros)
            .unwrap();
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        z.write_all(&zeros).unwrap();
        let z = z.finish().unwrap();
        // runs of 128 bytes, 1 MiB worth
        let pb: Vec<u8> = [0x81u8, 7].repeat(1 << 13);
        for (c, data) in [(5, &lz), (8, &z), (32773, &pb)] {
            let t = decode_tiff_samples(c, data, 16, 16, RGB).unwrap();
            assert_eq!(t.data.len(), 16 * 16 * 3, "compression {c}");
        }
        assert_eq!(lzw(&lz, 1000).unwrap().len(), 1000);
        assert_eq!(packbits(&pb, 1000).len(), 1000);
    }

    /// The example of the TIFF 6.0 specification (section 9).
    #[test]
    fn packbits_specification_example() {
        let packed = [
            0xFE, 0xAA, 0x02, 0x80, 0x00, 0x2A, 0xFD, 0xAA, 0x03, 0x80, 0x00, 0x2A, 0x22, 0xF7,
            0xAA,
        ];
        let want = [
            0xAA, 0xAA, 0xAA, 0x80, 0x00, 0x2A, 0xAA, 0xAA, 0xAA, 0xAA, 0x80, 0x00, 0x2A, 0x22,
            0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0xAA,
        ];
        assert_eq!(packbits(&packed, 24), want);
        assert_eq!(
            decode_tiff_samples(32773, &packed, 8, 1, RGB).unwrap().data,
            want
        );
    }

    #[test]
    fn horizontal_predictor_is_undone() {
        // per row: first pixel absolute, then differences
        let d = [10, 20, 30, 1, 2, 3, 1, 2, 3];
        let t = decode_tiff_samples(
            1,
            &d,
            3,
            1,
            Samples {
                predictor: 2,
                ..RGB
            },
        )
        .unwrap();
        assert_eq!(t.data, [10, 20, 30, 11, 22, 33, 12, 24, 36]);
    }

    #[test]
    fn grey_and_extra_samples_become_rgb() {
        let grey = Samples {
            per_pixel: 1,
            photometric: 1,
            ..RGB
        };
        assert_eq!(
            decode_tiff_samples(1, &[0, 200], 2, 1, grey).unwrap().data,
            [0, 0, 0, 200, 200, 200]
        );
        let white_is_zero = Samples {
            photometric: 0,
            ..grey
        };
        assert_eq!(
            decode_tiff_samples(1, &[0], 1, 1, white_is_zero)
                .unwrap()
                .data,
            [255, 255, 255]
        );
        let rgba = Samples {
            per_pixel: 4,
            ..RGB
        };
        assert_eq!(
            decode_tiff_samples(1, &[1, 2, 3, 4, 5, 6, 7, 8], 2, 1, rgba)
                .unwrap()
                .data,
            [1, 2, 3, 5, 6, 7]
        );
    }

    /// JPEG (7) is not a sample codec, nor is an unknown compression.
    #[rstest::rstest]
    #[case::jpeg(7, "TIFF: unsupported compression 7")]
    #[case::unknown(u16::MAX, "TIFF: unsupported compression 65535")]
    fn other_compressions_are_unsupported(#[case] compression: u16, #[case] want: &str) {
        match decode_tiff_samples(compression, &[0; 3], 1, 1, RGB) {
            Err(e @ crate::core::error::Error::Unsupported { .. }) => {
                assert_eq!(e.to_string(), want)
            }
            other => panic!("{:?}", other.map(|t| t.data.len())),
        }
    }

    #[test]
    fn truncated_rgb_is_padded() {
        assert_eq!(
            decode_tiff_samples(1, &[9], 1, 1, RGB).unwrap().data,
            [9, 0, 0]
        );
    }

    /// Libtiff's conversion of the default tags (the unit tests of `ycbcr.rs` check the tables).
    fn rgb(y: u8, cb: u8, cr: u8) -> [u8; 3] {
        TiffYcbcr::of(&Tables::new().tiff, TIFF_COEFFICIENTS, TIFF_REFERENCE).rgb(y, cb, cr)
    }

    /// 2x2 units over a 3 x 3 tile: four units, the right column and bottom row of units padded.
    #[test]
    fn ycbcr_units_cover_their_pixels_and_edges_are_cut() {
        #[rustfmt::skip]
        let d = [
            10, 20, 30, 40, 100, 150, // luma of pixels (0,0) (1,0) (0,1) (1,1), Cb, Cr
            50, 0, 60, 0, 90, 200,    // x = 2, padding at x = 3
            70, 80, 0, 0, 128, 128,   // y = 2, padding at y = 3
            90, 0, 0, 0, 30, 220,
        ];
        let t = decode_tiff_samples(1, &d, 3, 3, YCBCR).unwrap();
        let want: Vec<u8> = [
            [10, 100, 150],
            [20, 100, 150],
            [50, 90, 200],
            [30, 100, 150],
            [40, 100, 150],
            [60, 90, 200],
            [70, 128, 128],
            [80, 128, 128],
            [90, 30, 220],
        ]
        .iter()
        .flat_map(|&[y, cb, cr]| rgb(y, cb, cr))
        .collect();
        assert_eq!(t.data, want);
    }

    /// Every subsampling, through LZW, against a per-pixel reading of the units.
    #[test]
    fn ycbcr_subsamplings_through_lzw() {
        // under Miri, a smaller image: still partial units at the right and bottom edges
        let (w, h) = if cfg!(miri) {
            (5usize, 3usize)
        } else {
            (13, 7)
        };
        for sub in [
            [1, 1],
            [2, 1],
            [2, 2],
            [4, 1],
            [4, 2],
            [4, 4],
            [1, 2],
            [2, 4],
        ] {
            let s = ycbcr(sub);
            s.check().unwrap();
            let (uh, uv) = (sub[0] as usize, sub[1] as usize);
            let (across, down) = (w.div_ceil(uh), h.div_ceil(uv));
            let d: Vec<u8> = (0..across * down * (uh * uv + 2))
                .map(|i| (i * 89 % 256) as u8)
                .collect();
            let lz = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
                .encode(&d)
                .unwrap();
            let t = decode_tiff_samples(5, &lz, w as u32, h as u32, s).unwrap();
            for y in 0..h {
                for x in 0..w {
                    let u = &d[(y / uv * across + x / uh) * (uh * uv + 2)..];
                    let want = rgb(u[y % uv * uh + x % uh], u[uh * uv], u[uh * uv + 1]);
                    let o = (y * w + x) * 3;
                    assert_eq!(t.data[o..o + 3], want, "{sub:?} at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn ycbcr_predictor_without_subsampling() {
        let s = Samples {
            predictor: 2,
            ..ycbcr([1, 1])
        };
        s.check().unwrap();
        let t = decode_tiff_samples(1, &[100, 120, 140, 5, 250, 1], 2, 1, s).unwrap();
        assert_eq!(t.data[..3], rgb(100, 120, 140));
        assert_eq!(t.data[3..], rgb(105, 114, 141));
    }

    /// Studio-range ReferenceBlackWhite through the decode: 16 and 235 are black and white.
    #[test]
    fn ycbcr_reference_black_white_is_honoured() {
        let studio = Samples {
            ycbcr: Ycbcr {
                subsampling: [1, 1],
                reference: [16.0, 235.0, 128.0, 240.0, 128.0, 240.0],
                ..Ycbcr::DEFAULT
            },
            ..YCBCR
        };
        studio.check().unwrap();
        let t = decode_tiff_samples(1, &[16, 128, 128, 235, 128, 128], 2, 1, studio).unwrap();
        assert_eq!(t.data, [0, 0, 0, 255, 255, 255]);
    }

    /// Short or empty data pads the units with zeros.
    #[test]
    fn truncated_ycbcr_is_padded() {
        let t = decode_tiff_samples(1, &[200], 5, 3, YCBCR).unwrap();
        assert_eq!(t.data.len(), 5 * 3 * 3);
        assert_eq!(t.data[..3], rgb(200, 0, 0));
        assert_eq!(t.data[3 * 3..3 * 4], rgb(0, 0, 0));
        assert!(decode_tiff_samples(1, &[], 5, 3, YCBCR).is_ok());
    }

    const RGB16: Samples = Samples { bits: 16, ..RGB };

    /// Samples as 16-bit values in the given byte order.
    fn bytes16(v: &[u16], big_endian: bool) -> Vec<u8> {
        v.iter()
            .flat_map(|&v| {
                if big_endian {
                    v.to_be_bytes()
                } else {
                    v.to_le_bytes()
                }
            })
            .collect()
    }

    /// libtiff's reduction: RGB rounds to the nearest of 257 steps, grey keeps the high byte.
    #[test]
    fn sixteen_bit_samples_reduce_like_libtiff() {
        let v = [0, 128, 129, 385, 0x7f7f, 0x8080, 65406, 65535, 0x01ff];
        let rgb = [0, 0, 1, 1, 127, 128, 254, 255, 2];
        let grey = [0, 0, 0, 1, 0x7f, 0x80, 255, 255, 1];
        for big_endian in [false, true] {
            let s = Samples {
                big_endian,
                ..RGB16
            };
            let t = decode_tiff_samples(1, &bytes16(&v, big_endian), 3, 1, s).unwrap();
            assert_eq!(t.data, rgb, "big endian {big_endian}");
            let g = Samples {
                per_pixel: 1,
                photometric: 1,
                ..s
            };
            let t = decode_tiff_samples(1, &bytes16(&v, big_endian), 9, 1, g).unwrap();
            let want: Vec<u8> = grey.iter().flat_map(|&v| [v, v, v]).collect();
            assert_eq!(t.data, want, "big endian {big_endian}");
            // white is zero: 255 minus the high byte
            let t = decode_tiff_samples(
                1,
                &bytes16(&v, big_endian),
                9,
                1,
                Samples {
                    photometric: 0,
                    ..g
                },
            )
            .unwrap();
            let want: Vec<u8> = grey.iter().flat_map(|&v| [255 - v; 3]).collect();
            assert_eq!(t.data, want, "big endian {big_endian}");
        }
        // extra samples dropped after the reduction
        let rgba = Samples {
            per_pixel: 4,
            ..RGB16
        };
        let d = bytes16(&[0xffff, 0x8080, 0, 7, 257, 514, 771, 0], false);
        assert_eq!(
            decode_tiff_samples(1, &d, 2, 1, rgba).unwrap().data,
            [255, 128, 0, 1, 2, 3]
        );
    }

    /// Predictor 2 adds 16-bit values (wrapping), not bytes, before the reduction.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "zlib-rs 0.6.8's compressor (test data) is undefined behaviour under Miri (Stacked and Tree Borrows)"
    )]
    fn sixteen_bit_predictor_and_codecs() {
        let (w, h) = (37u32, 5u32);
        let vals: Vec<u16> = (0..w * h * 3).map(|i| (i * 40503 % 65536) as u16).collect();
        let want: Vec<u8> = vals
            .iter()
            .map(|&v| ((u32::from(v) + 128) / 257) as u8)
            .collect();
        let mut diff = vals.clone();
        for row in diff.chunks_exact_mut(w as usize * 3) {
            for i in (3..row.len()).rev() {
                row[i] = row[i].wrapping_sub(row[i - 3]);
            }
        }
        for big_endian in [false, true] {
            for (predictor, v) in [(1, &vals), (2, &diff)] {
                let s = Samples {
                    predictor,
                    big_endian,
                    ..RGB16
                };
                let d = bytes16(v, big_endian);
                let lzw = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
                    .encode(&d)
                    .unwrap();
                let mut z =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                z.write_all(&d).unwrap();
                let z = z.finish().unwrap();
                let zs = zstd::bulk::compress(&d, 3).unwrap();
                // PackBits literal runs of at most 128 bytes
                let pb: Vec<u8> = d
                    .chunks(128)
                    .flat_map(|c| [&[c.len() as u8 - 1][..], c].concat())
                    .collect();
                for (c, data) in [(1, &d), (5, &lzw), (8, &z), (50000, &zs), (32773, &pb)] {
                    let t = decode_tiff_samples(c, data, w, h, s).unwrap();
                    assert_eq!(
                        t.data, want,
                        "compression {c} predictor {predictor} big endian {big_endian}"
                    );
                }
            }
        }
    }

    /// Short 16-bit data is padded with zeros like 8-bit data, odd byte counts included; the raw
    /// size bound counts two bytes per sample.
    #[test]
    fn sixteen_bit_bounds() {
        assert_eq!(
            decode_tiff_samples(1, &[0xff, 0xff, 0xff], 2, 1, RGB16)
                .unwrap()
                .data,
            // 0xffff, 0x00ff (the odd byte, then zeros), 0
            [255, 1, 0, 0, 0, 0]
        );
        let side = 1u32 << 13;
        let big = Samples {
            per_pixel: 4,
            ..RGB16
        };
        // 2^27 pixels (the most a tile may have) of 16-bit RGBA: 1 GiB, refused
        assert!(matches!(
            decode_tiff_samples(1, &[], side, side << 1, big),
            Err(crate::core::error::Error::Decode { .. })
        ));
        let huge_spp = Samples {
            per_pixel: 64,
            bits: 8,
            ..RGB
        };
        // 2^24 pixels of 64 samples: 1 GiB, refused
        assert!(matches!(
            decode_tiff_samples(8, &[], 4096, 4096, huge_spp),
            Err(crate::core::error::Error::Decode { .. })
        ));
    }

    /// Empty tiles or strips (a width or height of 0): an empty RGB tile of that size. A width
    /// of 0 made the row loops of the predictor (rows of `w * spp` samples) and of the 16-bit
    /// reduction (rows of `w * spp * 2` bytes) take chunks of 0 bytes, a panic.
    #[rstest::rstest]
    #[case::width_0_predictor_2(Samples { predictor: 2, ..RGB }, 0, 4)]
    #[case::width_0_16_bit(RGB16, 0, 4)]
    #[case::width_0_16_bit_grey_predictor_2(Samples { per_pixel: 1, photometric: 1, predictor: 2, ..RGB16 }, 0, 4)]
    #[case::width_0_rgba(Samples { per_pixel: 4, ..RGB }, 0, 4)]
    #[case::width_0_ycbcr(ycbcr([2, 2]), 0, 4)]
    #[case::height_0_16_bit_predictor_2(Samples { predictor: 2, ..RGB16 }, 4, 0)]
    #[case::both_0(RGB, 0, 0)]
    #[cfg_attr(
        miri,
        ignore = "zlib-rs 0.6.8's compressor (test data) is undefined behaviour under Miri (Stacked and Tree Borrows)"
    )]
    fn empty_sizes_decode_to_empty_tiles(
        #[case] s: Samples,
        #[case] w: u32,
        #[case] h: u32,
        #[values(1, 8)] compression: u16,
    ) {
        let data = match compression {
            1 => Vec::new(),
            _ => {
                let mut z =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                z.write_all(&[]).unwrap();
                z.finish().unwrap()
            }
        };
        let t = decode_tiff_samples(compression, &data, w, h, s).unwrap();
        assert_eq!((t.width, t.height, t.data.len()), (w, h, 0));
    }
}
