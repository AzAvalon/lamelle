//! Zstandard frames into a buffer of known size, by lamelle-zstd (pure Rust; libzstd's bytes).

use crate::core::error::{CodecName, Result, decode_err};

thread_local! {
    /// One decoder a thread: it keeps its tables from one frame to the next.
    static DECODER: std::cell::RefCell<lamelle_zstd::Decoder> =
        std::cell::RefCell::new(lamelle_zstd::Decoder::new());
}

/// Exactly `n` bytes: more or fewer is an error.
pub(crate) fn exact(data: &[u8], n: usize) -> Result<Vec<u8>> {
    let out = DECODER
        .with_borrow_mut(|d| {
            d.set_options(lamelle_zstd::DecodeOptions::new());
            d.decode_to_vec(data, n)
        })
        .map_err(|e| decode_err(CodecName::Zstd, e))?;
    if out.len() != n {
        return Err(decode_err(
            CodecName::Zstd,
            format!("{} bytes decompressed, {n} expected", out.len()),
        ));
    }
    Ok(out)
}

/// The content of `data`, `cap` bytes at most.
pub(crate) fn at_most(data: &[u8], cap: usize) -> Result<Vec<u8>> {
    DECODER
        .with_borrow_mut(|d| {
            d.set_options(lamelle_zstd::DecodeOptions::new());
            d.decode_to_vec(data, cap)
        })
        .map_err(|e| decode_err(CodecName::Zstd, e))
}

/// The content of `data`, exactly the bytes of `out`.
pub(crate) fn fill(data: &[u8], out: &mut [u8]) -> Result<()> {
    let n = DECODER
        .with_borrow_mut(|d| {
            d.set_options(lamelle_zstd::DecodeOptions::new());
            d.decode_into(data, out)
        })
        .map_err(|e| decode_err(CodecName::Zstd, e))?;
    if n != out.len() {
        return Err(decode_err(
            CodecName::Zstd,
            format!("{n} bytes decompressed, {} expected", out.len()),
        ));
    }
    Ok(())
}

/// The window log a stream cut at `cap` bytes may declare: ceil(log2(cap)) + 1, within zstd's
/// window logs (2^10 at least, 2^27 its default limit). A larger window would be allocated by a
/// streaming decoder.
fn window_log(cap: usize) -> u32 {
    (usize::BITS - cap.saturating_sub(1).leading_zeros() + 1).clamp(10, 27)
}

/// The frame's bytes at the start of `out`, a tile's bytes, and their count. One pass: `out` is
/// the decoder's window, so the window a frame declares costs nothing more (libtiff streams its
/// frames without their size: 4 MiB windows for 192 KiB tiles; a crafted frame declares up to
/// 128 MiB). A stream longer than the tile is decoded up to the tile's bytes, its window at most
/// twice the tile ([`window_log`]).
pub(crate) fn prefix(data: &[u8], out: &mut [u8]) -> Result<usize> {
    DECODER.with_borrow_mut(|d| {
        d.set_options(lamelle_zstd::DecodeOptions::new());
        if let Ok(n) = d.decode_into(data, out) {
            return Ok(n);
        }
        let limits = lamelle_zstd::Limits::default().with_max_window_log(window_log(out.len()));
        d.set_options(lamelle_zstd::DecodeOptions::new().with_limits(limits));
        d.decode_prefix_into(data, out)
            .map_err(|e| decode_err(CodecName::Zstd, e))
    })
}
