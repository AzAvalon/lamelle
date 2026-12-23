//! Restart segments of one JPEG image decoded as one frame. NDPI and VMS store images too large
//! to decode whole, with restart markers; a block of segments is read and decoded on its own.

use bytes::Bytes;

use crate::core::{
    error::{CodecName, CorruptKind, Result, corrupt, decode_err},
    geom::Rect,
    source::{JpegColor, RestartJpeg},
};

use super::{
    super::env::{Env, Tile},
    decode::decode_scaled_region,
    header::{markers, patch_size},
    rust::decode_scaled,
};

/// Decodes `parts`, the segments of a block of `rj`'s image in decode order (consecutive ones
/// may be one part), as one frame of `width` x `height` pixels at 1/`denom` scale. The header is
/// copied with that frame size; with more than one segment the segment ends become RST0, RST1,
/// ... in block order and the last one EOI. A block of one segment is decoded as it is, unless
/// `ends_marked` (VMS), which wants every segment to end with a marker. With a `region` (in
/// the pixels at `denom`) only that part is decoded: the tile is the part, and the frame's size
/// comes with it. The components are what the header's markers say.
pub(crate) fn decode_block(
    env: Env<'_>,
    rj: &RestartJpeg,
    parts: &[Bytes],
    (width, height): (u32, u32),
    denom: u32,
    ends_marked: bool,
    region: Option<Rect>,
) -> Result<(Tile, (u32, u32))> {
    let (sw, sh) = (rj.segment.w, rj.segment.h);
    if sw == 0 || sh == 0 {
        return Err(decode_err(
            CodecName::Jpeg,
            "JPEG: restart segments of no pixel",
        ));
    }
    // at most one segment a pixel: within u64
    let k = u64::from(width.div_ceil(sw)) * u64::from(height.div_ceil(sh));
    let total = parts
        .iter()
        .try_fold(rj.header.len(), |n, d| n.checked_add(d.len()))
        .ok_or_else(|| decode_err(CodecName::Jpeg, "JPEG: block past the address space"))?;
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(&rj.header);
    if rj.header.get(rj.sof..rj.sof.saturating_add(9)).is_none() {
        return Err(decode_err(CodecName::Jpeg, "JPEG: SOF past the header"));
    }
    patch_size(&mut buf, rj.sof, width, height);
    for d in parts {
        buf.extend_from_slice(d);
    }
    if k > 1 || ends_marked {
        // segment ends become RST0, RST1... in block order, the last one EOI (merged ranges
        // hide where segments end: the markers are found in the data)
        let start = rj.header.len();
        let ends: Vec<usize> = markers(&buf[start..], false).map(|i| start + i).collect();
        if ends.len() as u64 != k || ends.last() != Some(&(buf.len() - 1)) {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                format!(
                    "JPEG: block of {k} restart segments has {} markers",
                    ends.len()
                ),
            ));
        }
        for (j, &e) in ends.iter().enumerate() {
            buf[e] = if j + 1 == ends.len() {
                0xd9
            } else {
                0xd0 + (j % 8) as u8
            };
        }
    }
    // the frame size is the one written into the header above
    match region {
        Some(r) => decode_scaled_region(env, &buf, denom, JpegColor::Auto, r),
        None => {
            let t = decode_scaled(env, &buf, denom, JpegColor::Auto, None)?;
            let full = (t.width, t.height);
            Ok((t, full))
        }
    }
}
