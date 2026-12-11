//! Zstandard frames into a buffer of known size: lamelle-zstd (pure Rust), or libzstd with the
//! feature `libzstd`. Both give the same bytes.

use crate::core::error::{CodecName, Result, decode_err};

#[cfg(not(feature = "libzstd"))]
thread_local! {
    /// One decoder a thread: it keeps its tables from one frame to the next.
    static DECODER: std::cell::RefCell<lamelle_zstd::Decoder> =
        std::cell::RefCell::new(lamelle_zstd::Decoder::new());
}

/// Exactly `n` bytes: more or fewer is an error.
pub(crate) fn exact(data: &[u8], n: usize) -> Result<Vec<u8>> {
    #[cfg(feature = "libzstd")]
    let out = zstd::bulk::decompress(data, n).map_err(|e| decode_err(CodecName::Zstd, e))?;
    #[cfg(not(feature = "libzstd"))]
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

/// The window log a stream cut at `cap` bytes may declare: ceil(log2(cap)) + 1, within zstd's
/// window logs (2^10 at least, 2^27 its default limit). A larger window would be allocated by a
/// streaming decoder.
fn window_log(cap: usize) -> u32 {
    (usize::BITS - cap.saturating_sub(1).leading_zeros() + 1).clamp(10, 27)
}

/// At most `cap` bytes. One pass into a buffer of the tile's size: that buffer is the decoder's
/// window, so the window a frame declares costs nothing more (libtiff streams its frames without
/// their size: 4 MiB windows for 192 KiB tiles; a crafted frame declares up to 128 MiB). A stream
/// longer than the tile is decoded up to the tile's bytes, its window at most twice the tile
/// ([`window_log`]).
pub(crate) fn prefix(data: &[u8], cap: usize) -> Result<Vec<u8>> {
    #[cfg(feature = "libzstd")]
    {
        use std::io::Read;
        if let Ok(out) = zstd::bulk::decompress(data, cap) {
            return Ok(out);
        }
        let mut out = Vec::with_capacity(cap);
        zstd::stream::read::Decoder::new(data)
            .and_then(|mut d| {
                d.window_log_max(window_log(cap))?;
                d.take(cap as u64).read_to_end(&mut out)
            })
            .map_err(|e| decode_err(CodecName::Zstd, e))?;
        Ok(out)
    }
    #[cfg(not(feature = "libzstd"))]
    DECODER.with_borrow_mut(|d| {
        let mut out = vec![0u8; cap];
        d.set_options(lamelle_zstd::DecodeOptions::new());
        if let Ok(n) = d.decode_into(data, &mut out) {
            out.truncate(n);
            return Ok(out);
        }
        let limits = lamelle_zstd::Limits::default().with_max_window_log(window_log(cap));
        d.set_options(lamelle_zstd::DecodeOptions::new().with_limits(limits));
        let n = d
            .decode_prefix_into(data, &mut out)
            .map_err(|e| decode_err(CodecName::Zstd, e))?;
        out.truncate(n);
        Ok(out)
    })
}
