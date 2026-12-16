//! The size checks every decoder makes before it allocates for a frame.

use crate::core::{
    error::{CodecName, CorruptKind, Result, corrupt, decode_err},
    limits::Limits,
};

/// Fails when a stream's own header declares a `width` x `height` frame larger, on either side,
/// than `declared`: the frame its container gives it (a TIFF tile, a DICOM frame), `None` when
/// the container gives none. A few header bytes would otherwise make every read decode
/// thousands of times the work the container declares. A smaller frame is the caller's to
/// handle. Then [`check_size`].
pub(crate) fn check_frame(
    codec: CodecName,
    width: u64,
    height: u64,
    declared: Option<(u32, u32)>,
    limits: &Limits,
) -> Result<()> {
    if let Some((dw, dh)) = declared
        && (width > u64::from(dw) || height > u64::from(dh))
    {
        return Err(corrupt(
            CorruptKind::Inconsistent,
            format!("{codec} frame {width}x{height} larger than the {dw}x{dh} declared"),
        ));
    }
    check_size(codec, width, height, limits)
}

/// Fails when a `width` x `height` image is larger than [`Limits::decode_pixels`]: a stream
/// declaring more is refused before anything is allocated.
pub(crate) fn check_size(codec: CodecName, width: u64, height: u64, limits: &Limits) -> Result<()> {
    let max = limits.decode_pixels;
    match width.checked_mul(height) {
        Some(n) if n <= max => Ok(()),
        _ => Err(decode_err(
            codec,
            format!("{width}x{height} pixels, more than {max}"),
        )),
    }
}
