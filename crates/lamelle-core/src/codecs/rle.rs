//! DICOM RLE Lossless frames.

use crate::core::error::{CodecName, Result, decode_err};

use super::{
    check::check_size,
    env::{Env, Tile},
    expand::interleave,
    fields::le_u32,
    samples::packbits,
};

/// An RLE Lossless frame (PS3.5 G): a 64-byte header with the number of segments and up to 15
/// offsets, then one PackBits segment per component (8-bit R, G, B).
pub(crate) fn rle(env: Env<'_>, data: &[u8], w: u32, h: u32) -> Result<Tile> {
    // the frame size from the header: a few MiB of runs expand to any size (the other codecs
    // check the size their stream declares)
    check_size(CodecName::Rle, u64::from(w), u64::from(h), env.limits)?;
    let n = w as usize * h as usize;
    let u = |i: usize| le_u32(data, 4 * i).map(|v| v as usize);
    if u(0) != Some(3) {
        return Err(decode_err(
            CodecName::Rle,
            format!("{:?} segments, 3 expected", u(0)),
        ));
    }
    let mut planes = Vec::with_capacity(3);
    for i in 1..=3 {
        let start = u(i).unwrap_or(0);
        let end = if i < 3 {
            u(i + 1).unwrap_or(0)
        } else {
            data.len()
        };
        if start < 64 || start > end || end > data.len() {
            return Err(decode_err(
                CodecName::Rle,
                format!("segment {i} at {start}..{end}"),
            ));
        }
        let p = packbits(&data[start..end], n);
        if p.len() < n {
            return Err(decode_err(
                CodecName::Rle,
                format!("segment {i}: {} of {n} bytes", p.len()),
            ));
        }
        planes.push(p);
    }
    Ok(Tile::vec(
        w,
        h,
        interleave(&planes[0], &planes[1], &planes[2]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::env::{TestEnv, TestTile};

    /// The decode with the codec tests' arguments, on buffers and limits of its own.
    fn rle(data: &[u8], w: u32, h: u32) -> Result<TestTile> {
        let t = TestEnv::new();
        super::rle(t.env(), data, w, h).map(TestTile::from)
    }

    /// PackBits literal runs of at most 128 bytes.
    fn literal(p: &[u8]) -> Vec<u8> {
        p.chunks(128)
            .flat_map(|c| std::iter::once((c.len() - 1) as u8).chain(c.iter().copied()))
            .collect()
    }

    #[test]
    fn rle_frames_are_planes_of_packbits() {
        let (w, h) = (20u32, 10u32);
        let n = (w * h) as usize;
        let planes: Vec<Vec<u8>> = (0..3)
            .map(|c| (0..n).map(|i| (i * (c + 1)) as u8).collect())
            .collect();
        // segment 1 literal, 2 a replicate run of one value, 3 literal
        let segs = [
            literal(&planes[0]),
            {
                let mut v = Vec::new();
                for _ in 0..n / 100 {
                    v.extend_from_slice(&[(1 - 100i8) as u8, 7]);
                }
                v
            },
            literal(&planes[2]),
        ];
        let mut frame = vec![0u8; 64];
        frame[..4].copy_from_slice(&3u32.to_le_bytes());
        for (i, s) in segs.iter().enumerate() {
            let at = frame.len() as u32;
            frame[4 + 4 * i..8 + 4 * i].copy_from_slice(&at.to_le_bytes());
            frame.extend_from_slice(s);
        }
        let t = rle(&frame, w, h).unwrap();
        for (i, p) in t.data.as_chunks::<3>().0.iter().enumerate() {
            assert_eq!(*p, [planes[0][i], 7, planes[2][i]]);
        }
        // a segment cut short
        assert!(rle(&frame[..frame.len() - 10], w, h).is_err());
        frame[..4].copy_from_slice(&2u32.to_le_bytes());
        assert!(rle(&frame, w, h).is_err());
    }

    /// A frame size from the header past the decodable limit is refused before the runs are
    /// expanded: replicate runs of 2 bytes each would fill 4 GiB planes.
    #[test]
    fn rle_frames_are_bounded() {
        let mut frame = vec![0u8; 64];
        frame[..4].copy_from_slice(&3u32.to_le_bytes());
        for i in 0..3 {
            frame[4 + 4 * i..8 + 4 * i].copy_from_slice(&(64 + 2 * i as u32).to_le_bytes());
        }
        frame.extend_from_slice(&[(1 - 128i16) as u8, 0, (1 - 128i16) as u8, 0, 0x81, 0]);
        let e = rle(&frame, 65535, 65535).err().unwrap().to_string();
        assert!(e.contains("65535x65535"), "{e}");
    }

    /// A segment offset pointing inside the 64-byte header is refused, even when the header
    /// bytes from there would expand to a whole plane (zeros: literal runs of one 0); the same
    /// frame with the segment past the header decodes.
    #[test]
    fn segments_inside_the_header_are_refused() {
        let (w, h) = (2u32, 2u32);
        let frame = |first: u32| {
            let mut f = vec![0u8; 64];
            f[..4].copy_from_slice(&3u32.to_le_bytes());
            let starts = [first, 64 + 8, 64 + 16];
            for (i, s) in starts.iter().enumerate() {
                f[4 + 4 * i..8 + 4 * i].copy_from_slice(&s.to_le_bytes());
            }
            // three literal runs of 4 bytes, 8 bytes apart
            for v in [1u8, 2, 3] {
                f.extend_from_slice(&[3, v, v, v, v, 0, 0, 0]);
            }
            f
        };
        let t = rle(&frame(64), w, h).unwrap();
        assert!(t.data.as_chunks::<3>().0.iter().all(|p| *p == [1, 2, 3]));
        for first in [16, 63] {
            let e = rle(&frame(first), w, h).err().unwrap();
            assert_eq!(
                e.to_string(),
                format!("RLE decode error: segment 1 at {first}..72")
            );
        }
    }

    #[test]
    fn planar_native_frames_are_interleaved() {
        assert_eq!(interleave(&[1, 2], &[3, 4], &[5, 6]), [1, 3, 5, 2, 4, 6]);
    }
}
