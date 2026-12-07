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

/// Which back-ends decode: the pure-Rust ones, or the C ones that are built.
#[derive(Clone, Copy)]
pub(crate) struct Backends {
    pub pure: bool,
}

/// Runs `f` with an [`Env`] of `b`'s back-ends, then checks what it decoded: a decoder trusting
/// the stream's sizes is a bug the library catches (`Chunk::checked`), the fuzzer should find.
fn run(b: Backends, f: impl FnOnce(Env<'_>) -> Result<Tile>) {
    let (tables, bufs, limits) = (Tables::new(), BufPool::new(0), Limits::DEFAULT);
    let env = Env {
        turbo: !b.pure && cfg!(feature = "turbojpeg"),
        openjpeg: !b.pure && cfg!(feature = "openjpeg"),
        tables: &tables,
        bufs: &bufs,
        limits: &limits,
        cores: 1,
    };
    if let Ok(t) = f(env)
        && let Err(e) = t.into_chunk()
    {
        panic!("{e}");
    }
}

pub(crate) fn jpeg(b: Backends, data: &[u8], tables: Option<&[u8]>, coding: JpegColor) {
    run(b, |e| jpeg::decode(e, data, tables, coding, None));
}

pub(crate) fn jpeg_scaled(b: Backends, data: &[u8], denom: u32) {
    run(b, |e| jpeg::decode_scaled(e, data, denom, None));
}

pub(crate) fn jpeg_deep(b: Backends, data: &[u8], coding: JpegColor, stored: u32) {
    run(b, |e| jpeg::decode_deep(e, data, coding, stored, None));
}

pub(crate) fn j2k(b: Backends, data: &[u8], ycbcr: bool, shift: u32) {
    run(b, |e| j2k::decode_reduced(e, data, ycbcr, shift, None));
    let _ = j2k::codestream_mct(data);
}

pub(crate) fn jpegxr(data: &[u8], w: u32, h: u32, wide: bool) {
    run(Backends { pure: true }, |e| {
        jpegxr::decode_rgb(e, data, w, h, wide)
    });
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
    run(Backends { pure: true }, |e| {
        samples::decode_tiff_samples(e, compression, data, w, h, s)
    });
}

pub(crate) fn dicom_rle(data: &[u8], w: u32, h: u32) {
    run(Backends { pure: true }, |e| rle::rle(e, data, w, h));
}
