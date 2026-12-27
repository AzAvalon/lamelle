//! Chunks behind byte codecs ([`Packed`]): the steps undone in memory bounded by the size of the
//! chunk, then the samples or the image they held.

use std::{borrow::Cow, io::Read};

use flate2::bufread::MultiGzDecoder;

use crate::core::{
    buf::PoolBuf,
    cursor::{to_usize, wide},
    error::{CodecName, CorruptKind, Error, Result, corrupt, decode_err},
    source::{ByteStep, Packed},
};

use super::{check::check_size, crc32c::verified, env::Env, jpeg::parse_header, zstandard};

/// The most bytes a step may give on the way to `samples` bytes of pixels: an image, or a
/// compressed stream, of pixels that do not compress is a little longer than they are.
fn most(samples: u64) -> u64 {
    samples.saturating_add(samples / 8).saturating_add(64 << 10)
}

/// The bytes of a `width` x `height` image of `samples` bytes a pixel, within the decode limit.
fn image_bytes(env: Env<'_>, name: CodecName, size: (u32, u32), samples: u64) -> Result<u64> {
    let (w, h) = (u64::from(size.0), u64::from(size.1));
    check_size(name, w, h, env.limits)?;
    Ok((w * h).saturating_mul(samples))
}

/// The stream of the inner codec of `packed`, for an image of `size`.
pub(super) fn stream<'a>(
    env: Env<'_>,
    packed: &Packed,
    data: &'a [u8],
    size: (u32, u32),
) -> Result<Cow<'a, [u8]>> {
    let name = packed.inner.ability().name;
    let cap = to_usize(most(image_bytes(env, name, size, 3)?))?;
    packed
        .steps
        .iter()
        .try_fold(Cow::Borrowed(data), |data, &step| undone(step, data, cap))
}

/// Fails for a JPEG image that does not hold what its chunk does: 8 bits of as many colours. The
/// decoder would make RGB of it. A stream without a header is left to the decoder.
pub(super) fn check_jpeg(packed: &Packed, stream: &[u8]) -> Result<()> {
    let Ok(Some(h)) = parse_header(stream) else {
        return Ok(());
    };
    // in the frame header: its marker, its length, then the precision, two sides, the components
    let (bits, colors) = (stream.get(h.sof + 4), stream.get(h.sof + 9));
    match (bits, colors) {
        (Some(8), Some(&n)) if n == packed.colors => Ok(()),
        (Some(bits), Some(n)) => Err(decode_err(
            CodecName::Jpeg,
            format!(
                "an image of {n} colours of {bits} bits, in a chunk of {} of 8",
                packed.colors
            ),
        )),
        _ => Ok(()),
    }
}

/// The samples of `packed`, `each` bytes a pixel of an image of `size`: exactly as many.
pub(super) fn samples(
    env: Env<'_>,
    packed: &Packed,
    data: &[u8],
    size: (u32, u32),
    each: u8,
) -> Result<PoolBuf<u8>> {
    let len = image_bytes(env, CodecName::Raw, size, u64::from(each))?;
    let (n, cap) = (to_usize(len)?, to_usize(most(len))?);
    let mut data = Cow::Borrowed(data);
    let mut steps = packed.steps.iter().copied().peekable();
    while let Some(step) = steps.next() {
        if steps.peek().is_none() && step != ByteStep::Crc32c {
            // the last one writes the samples where they stay
            let mut out = env.bufs.for_overwrite::<u8>(n);
            fill(step, &data, &mut out)?;
            return Ok(out);
        }
        data = undone(step, data, cap)?;
    }
    if data.len() != n {
        return Err(corrupt(
            CorruptKind::Inconsistent,
            format!("a chunk of {} bytes of samples, not {n}", data.len()),
        ));
    }
    Ok(env.bufs.pixels_from(&data))
}

/// `data` before `step`, `cap` bytes at most.
fn undone(step: ByteStep, data: Cow<'_, [u8]>, cap: usize) -> Result<Cow<'_, [u8]>> {
    match step {
        ByteStep::Zstd => zstandard::at_most(&data, cap).map(Cow::Owned),
        ByteStep::Gzip => {
            let mut out = Vec::new();
            MultiGzDecoder::new(&data[..])
                .take(wide(cap).saturating_add(1))
                .read_to_end(&mut out)
                .map_err(|e| decode_err(CodecName::Deflate, e))?;
            if out.len() > cap {
                return Err(too_long(cap));
            }
            Ok(Cow::Owned(out))
        }
        ByteStep::Crc32c => match data {
            Cow::Borrowed(d) => verified(d).map(Cow::Borrowed).ok_or_else(damaged),
            Cow::Owned(mut d) => {
                let n = verified(&d).map(<[u8]>::len).ok_or_else(damaged)?;
                d.truncate(n);
                Ok(Cow::Owned(d))
            }
        },
    }
}

/// The bytes of `data` before the compression `step`, exactly `out`.
fn fill(step: ByteStep, data: &[u8], out: &mut [u8]) -> Result<()> {
    if step == ByteStep::Zstd {
        return zstandard::fill(data, out);
    }
    let failed = |e: std::io::Error| decode_err(CodecName::Deflate, e);
    let mut dec = MultiGzDecoder::new(data);
    dec.read_exact(out).map_err(failed)?;
    // nothing more, and the checksum of what was read
    if dec.read(&mut [0]).map_err(failed)? != 0 {
        return Err(too_long(out.len()));
    }
    Ok(())
}

#[cold]
fn too_long(cap: usize) -> Error {
    decode_err(CodecName::Deflate, format!("more than {cap} bytes"))
}

#[cold]
fn damaged() -> Error {
    corrupt(
        CorruptKind::Inconsistent,
        "a chunk that is not the one its checksum (CRC-32C) was made of",
    )
}
