//! The decoders as the fuzz entry points (`crate::fuzzing`) call them: the codec tests'
//! arguments, buffers and limits of their own, and every decoded image checked to fill its size.

use crate::core::{
    buf::BufPool,
    error::Result,
    limits::Limits,
    source::{JpegColor, Samples, Ycbcr},
};

use super::{
    env::{Env, Tile},
    j2k, jpeg, jpegxr, rle, samples,
    ycbcr::Tables,
};

pub(crate) use samples::SAMPLE_COMPRESSIONS;

/// Runs `f` with an [`Env`] of its own, then checks what it decoded: a decoder trusting the
/// stream's sizes is a bug the library catches (`Chunk::checked`), the fuzzer should find.
fn run(f: impl FnOnce(Env<'_>) -> Result<Tile>) {
    let (tables, bufs, limits) = (Tables::new(), BufPool::new(0), Limits::DEFAULT);
    let env = Env {
        tables: &tables,
        bufs: &bufs,
        limits: &limits,
    };
    if let Ok(t) = f(env)
        && let Err(e) = t.into_chunk()
    {
        panic!("{e}");
    }
}

pub(crate) fn jpeg(data: &[u8], tables: Option<&[u8]>, coding: JpegColor) {
    run(|e| jpeg::decode(e, data, tables, coding, 0, None, None).map(|(t, _)| t));
}

pub(crate) fn jpeg_scaled(data: &[u8], denom: u32) {
    run(|e| jpeg::decode_scaled(e, data, denom, JpegColor::Auto, None));
}

pub(crate) fn jpeg_deep(data: &[u8], coding: JpegColor, stored: u32) {
    run(|e| jpeg::decode_deep(e, data, coding, stored, None));
}

pub(crate) fn j2k(data: &[u8], ycbcr: bool, shift: u32) {
    run(|e| j2k::decode(e, data, ycbcr, shift, None, None).map(|(t, _)| t));
    let _ = j2k::codestream_mct(data);
}

pub(crate) fn jpegxr(data: &[u8], w: u32, h: u32, wide: bool) {
    run(|e| jpegxr::decode_rgb(e, data, w, h, wide, None));
}

pub(crate) fn tiff_samples(
    compression: u16,
    data: &[u8],
    (w, h): (u32, u32),
    (per_pixel, bits, predictor, photometric): (u16, u16, u16, u16),
    subsampling: [u16; 2],
    big_endian: bool,
) {
    let s = Samples {
        per_pixel,
        bits,
        predictor,
        photometric,
        ycbcr: Ycbcr {
            subsampling,
            ..Ycbcr::DEFAULT
        },
        big_endian,
    };
    run(|e| samples::decode_tiff_samples(e, compression, data, w, h, s));
}

pub(crate) fn dicom_rle(data: &[u8], w: u32, h: u32) {
    run(|e| rle::rle(e, data, w, h));
}
