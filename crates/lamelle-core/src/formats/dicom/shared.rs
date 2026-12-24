//! A walked frame index as the workers of a browser page share it and as the disk cache keeps it
//! for the next open (`Tables::parsed_shared`): the walk reads the whole pixel data, its result
//! is a few bytes a frame. What another worker or a disk gave is untrusted: refused unless a walk
//! of this file could have given it.

use super::file::FrameIndex;
use crate::core::cursor::wide;

/// The name of the shared table and of its encoding.
pub(super) const SHARED_INDEX: &str = "dicom-frame-index-1";
const INDEX_MAGIC: &[u8; 4] = b"LMFI";

/// Appends `v` as a LEB128 varint.
fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// The LEB128 varint at `*at`, moving past it; `None` past the end or past 64 bits.
fn get_varint(b: &[u8], at: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*at)?;
        *at += 1;
        let low = u64::from(byte & 0x7f);
        if shift == 63 && low > 1 {
            return None;
        }
        v |= low << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// A walked index for sharing: the file's size and frame count, then each frame as the gap
/// since the previous one's end (from `first`) and its length.
pub(super) fn encode_index(len: u64, first: u64, i: &FrameIndex) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + i.ranges.len() * 4);
    out.extend_from_slice(INDEX_MAGIC);
    put_varint(&mut out, len);
    put_varint(&mut out, wide(i.ranges.len()));
    let mut prev = first;
    for &(start, end) in &i.ranges {
        put_varint(&mut out, start - prev);
        put_varint(&mut out, end - start);
        prev = end;
    }
    out
}

/// A shared index of a file of `len` bytes and `frames` frames whose pixel data starts at
/// `first`: untrusted bytes (another worker, the disk), so `None` unless it is one a walk of
/// this file could give: the same size and frame count, frames in order from `first`, each one
/// at least an item header long and within the file, every byte read.
pub(super) fn decode_index(b: &[u8], len: u64, first: u64, frames: u64) -> Option<FrameIndex> {
    let rest = b.strip_prefix(INDEX_MAGIC)?;
    let mut at = 0;
    if get_varint(rest, &mut at)? != len || get_varint(rest, &mut at)? != frames {
        return None;
    }
    // two bytes a frame at least: never more frames than the bytes could hold
    if frames > wide(rest.len().saturating_sub(at) / 2) {
        return None;
    }
    let mut ranges = Vec::with_capacity(usize::try_from(frames).ok()?);
    let mut prev = first;
    for _ in 0..frames {
        let start = prev.checked_add(get_varint(rest, &mut at)?)?;
        let n = get_varint(rest, &mut at)?;
        let end = start.checked_add(n)?;
        if n < 8 || end > len {
            return None;
        }
        ranges.push((start, end));
        prev = end;
    }
    (at == rest.len()).then_some(FrameIndex { ranges })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> FrameIndex {
        FrameIndex {
            ranges: vec![(1000, 1100), (1100, 5000), (5008, 9000)],
        }
    }

    #[test]
    fn a_walked_index_round_trips() {
        let b = encode_index(10_000, 1000, &index());
        let i = decode_index(&b, 10_000, 1000, 3).unwrap();
        assert_eq!(i.ranges, index().ranges);
    }

    /// Bytes from another worker or the disk: anything a walk of this file could not give is
    /// refused, never trusted.
    #[test]
    fn a_shared_index_that_does_not_fit_is_refused() {
        let b = encode_index(10_000, 1000, &index());
        // another file: size, frame count, pixel data start
        assert!(decode_index(&b, 9_999, 1000, 3).is_none());
        assert!(decode_index(&b, 10_000, 1000, 4).is_none());
        assert!(decode_index(&b, 10_000, 1000, 2).is_none());
        // frames past the end of the file
        let past = FrameIndex {
            ranges: vec![(1000, 1100), (1100, 5000), (5008, 10_001)],
        };
        assert!(decode_index(&encode_index(10_000, 1000, &past), 10_000, 1000, 3).is_none());
        // a frame shorter than an item header
        let short = FrameIndex {
            ranges: vec![(1000, 1004)],
        };
        assert!(decode_index(&encode_index(10_000, 1000, &short), 10_000, 1000, 1).is_none());
        // cut, trailing bytes, another magic, empty
        assert!(decode_index(&b[..b.len() - 1], 10_000, 1000, 3).is_none());
        let mut long = b.clone();
        long.push(0);
        assert!(decode_index(&long, 10_000, 1000, 3).is_none());
        assert!(decode_index(b"XXXX", 10_000, 1000, 0).is_none());
        assert!(decode_index(&[], 10_000, 1000, 0).is_none());
        // a frame count far past what the bytes hold: refused before anything is allocated
        let mut huge = INDEX_MAGIC.to_vec();
        put_varint(&mut huge, 10_000);
        put_varint(&mut huge, 1 << 24);
        assert!(decode_index(&huge, 10_000, 1000, 1 << 24).is_none());
        // a frame count no memory holds: refused, not a capacity overflow
        let mut vast = INDEX_MAGIC.to_vec();
        put_varint(&mut vast, 10_000);
        put_varint(&mut vast, 1 << 60);
        assert!(decode_index(&vast, 10_000, 1000, 1 << 60).is_none());
        // gaps that overflow, and a varint past 64 bits
        let mut over = INDEX_MAGIC.to_vec();
        put_varint(&mut over, u64::MAX);
        put_varint(&mut over, 1);
        put_varint(&mut over, u64::MAX);
        put_varint(&mut over, 8);
        assert!(decode_index(&over, u64::MAX, 1000, 1).is_none());
        let mut wide = INDEX_MAGIC.to_vec();
        wide.extend_from_slice(&[0xff; 10]);
        wide.push(0x01);
        assert!(decode_index(&wide, 10_000, 1000, 0).is_none());
    }

    #[test]
    fn varints_round_trip() {
        for v in [0, 1, 127, 128, 300, u64::from(u32::MAX), u64::MAX] {
            let mut b = Vec::new();
            put_varint(&mut b, v);
            let mut at = 0;
            assert_eq!(get_varint(&b, &mut at), Some(v));
            assert_eq!(at, b.len());
        }
    }
}
