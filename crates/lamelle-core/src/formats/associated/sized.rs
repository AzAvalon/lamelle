//! An associated image sized by its first read: a JPEG, a PNG or a BMP in a file that the open
//! does not read.

use std::{ops::Range, sync::Arc};

use smallvec::smallvec;

use crate::core::{
    error::{CodecName, CorruptKind, Limit, Result, corrupt, decode_err, exceeded},
    geom::Size,
    plan::{PlanError, Tables},
    source::{AssociatedDesc, BlobId, ChunkIndex, Codec, Loc},
};

use super::{
    image::{jpeg_codec, one_chunk, whole},
    jpeg::Header,
};

/// The format of a whole image sized by its first read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WholeFormat {
    Jpeg,
    Png,
    /// Uncompressed 24-bit BMP.
    Bmp,
}

impl WholeFormat {
    /// The codec of one frame of exactly the size its header gives.
    fn codec(self) -> Codec {
        match self {
            WholeFormat::Jpeg => jpeg_codec(),
            WholeFormat::Png => Codec::Png,
            WholeFormat::Bmp => Codec::Bmp,
        }
    }
}

/// The associated image `name`: the whole image of `format` at `range` of `blob`, sized by its
/// first read (MIRAX, whose images are in data files the open does not read). It is listed
/// with size 0; each read fetches its header as table bytes, locates it with its size, and
/// decodes it. A damaged one, or one not in the file, fails each read with its error.
/// A range past `tile_bytes` fails each read on that limit before any fetch.
pub(crate) fn sized_on_read(
    name: &str,
    format: WholeFormat,
    blob: BlobId,
    range: Range<u64>,
    tile_bytes: u64,
) -> AssociatedDesc {
    let index = Arc::new(SizedOnRead {
        format,
        blob,
        range,
        tile_bytes,
    });
    one_chunk(name, Size { w: 0, h: 0 }, smallvec![format.codec()], index)
}

/// Bytes of a PNG up to the end of its IHDR width and height: the signature (8), the chunk's
/// length and type (8), the width and the height (4 each, big-endian).
const PNG_HEADER: u64 = 24;
/// Bytes of a BMP up to the end of its info header's height: the file header (14), the info
/// header's size (4), the width and the height (4 each, little-endian, signed).
const BMP_HEADER: u64 = 26;

/// The size the header `b` of a PNG declares; `b` holds at least its first [`PNG_HEADER`]
/// bytes when the image has them.
fn png_size(b: &[u8]) -> Result<Size> {
    let (Some(head), Some(w), Some(h)) = (b.get(..16), be_u32(b, 16), be_u32(b, 20)) else {
        return Err(corrupt(CorruptKind::Truncated, "PNG: no header"));
    };
    if &head[..8] != b"\x89PNG\r\n\x1a\n" || &head[12..16] != b"IHDR" {
        return Err(decode_err(CodecName::Png, "no IHDR header"));
    }
    if w == 0 || h == 0 {
        return Err(decode_err(
            CodecName::Png,
            format!("an image of {w}x{h} pixels"),
        ));
    }
    Ok(Size { w, h })
}

/// The size the header `b` of a BMP declares (a negative height is a top-down image); `b`
/// holds at least its first [`BMP_HEADER`] bytes when the image has them.
fn bmp_size(b: &[u8]) -> Result<Size> {
    let (Some(head), Some(w), Some(h)) = (b.get(..2), le_i32(b, 18), le_i32(b, 22)) else {
        return Err(corrupt(CorruptKind::Truncated, "BMP: no header"));
    };
    if head != b"BM" {
        return Err(decode_err(CodecName::Bmp, "no header"));
    }
    match (u32::try_from(w), h.unsigned_abs()) {
        (Ok(w @ 1..), h @ 1..) => Ok(Size { w, h }),
        _ => Err(decode_err(
            CodecName::Bmp,
            format!("an image of {w}x{h} pixels"),
        )),
    }
}

fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_be_bytes(b.get(at..end)?.try_into().ok()?))
}

fn le_i32(b: &[u8], at: usize) -> Option<i32> {
    let end = at.checked_add(4)?;
    Some(i32::from_le_bytes(b.get(at..end)?.try_into().ok()?))
}

/// The one chunk of an associated image whose size its header gives at the read.
struct SizedOnRead {
    format: WholeFormat,
    blob: BlobId,
    range: Range<u64>,
    /// The slide's [`Limits::tile_bytes`](crate::core::limits::Limits::tile_bytes).
    tile_bytes: u64,
}

impl SizedOnRead {
    /// The size the header declares: a JPEG's read in rounds, a PNG's or BMP's of a fixed length.
    /// An image past `tile_bytes` fails here, before any fetch: its read would fetch it whole.
    fn size(&self, t: &Tables<'_>) -> Result<Size, PlanError> {
        let Range { start, end } = self.range;
        let Some(len) = end.checked_sub(start) else {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                format!("image at {start}..{end}"),
            )));
        };
        if len > self.tile_bytes {
            return Err(PlanError::Fail(exceeded(
                Limit::TileBytes,
                len,
                self.tile_bytes,
            )));
        }
        let first = |n: u64| t.bytes(self.blob, start..start.saturating_add(n).min(end));
        match self.format {
            WholeFormat::Jpeg => {
                let mut header = Header::new(self.range.clone());
                loop {
                    // the bytes of the earlier rounds are pinned by the read
                    let more = t.bytes(self.blob, header.next())?;
                    if let Some(size) = header.push(more).map_err(PlanError::Fail)? {
                        return Ok(size);
                    }
                }
            }
            WholeFormat::Png => png_size(&first(PNG_HEADER)?),
            WholeFormat::Bmp => bmp_size(&first(BMP_HEADER)?),
        }
        .map_err(PlanError::Fail)
    }
}

impl ChunkIndex for SizedOnRead {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        let size = self.size(t)?;
        out.extend(
            chunks
                .iter()
                .map(|&c| (c == 0).then(|| whole(self.blob, &self.range, size))),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// The first bytes of a PNG of `w` x `h`: signature, IHDR length and type, size.
    fn png_head(w: u32, h: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b
    }

    /// The first bytes of a BMP of `w` x `h`: file header, info header size, size.
    fn bmp_head(w: i32, h: i32) -> Vec<u8> {
        let mut b = b"BM".to_vec();
        b.extend_from_slice(&[0; 12]);
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&w.to_le_bytes());
        b.extend_from_slice(&h.to_le_bytes());
        b
    }

    /// Sizes from hostile PNG headers: cut short, another signature or chunk, sides of 0.
    #[rstest]
    #[case::whole(png_head(3, 2), Ok((3, 2)))]
    #[case::largest(png_head(u32::MAX, u32::MAX), Ok((u32::MAX, u32::MAX)))]
    #[case::cut(png_head(3, 2)[..23].to_vec(), Err("PNG: no header"))]
    #[case::empty(Vec::new(), Err("PNG: no header"))]
    #[case::not_png({ let mut b = png_head(3, 2); b[1] = b'Q'; b }, Err("no IHDR header"))]
    #[case::not_ihdr({ let mut b = png_head(3, 2); b[12] = b'X'; b }, Err("no IHDR header"))]
    #[case::width_0(png_head(0, 2), Err("0x2 pixels"))]
    #[case::height_0(png_head(3, 0), Err("3x0 pixels"))]
    fn png_sizes(#[case] b: Vec<u8>, #[case] want: std::result::Result<(u32, u32), &str>) {
        match (png_size(&b), want) {
            (Ok(s), Ok(want)) => assert_eq!((s.w, s.h), want),
            (Err(e), Err(want)) => assert!(e.to_string().contains(want), "{e}"),
            (got, want) => panic!("{got:?}, want {want:?}"),
        }
    }

    /// Sizes from hostile BMP headers: a negative height is top-down, a negative width or a
    /// side of 0 is refused.
    #[rstest]
    #[case::bottom_up(bmp_head(3, 2), Ok((3, 2)))]
    #[case::top_down(bmp_head(3, -2), Ok((3, 2)))]
    #[case::height_min(bmp_head(1, i32::MIN), Ok((1, 1 << 31)))]
    #[case::cut(bmp_head(3, 2)[..25].to_vec(), Err("BMP: no header"))]
    #[case::not_bmp({ let mut b = bmp_head(3, 2); b[0] = b'P'; b }, Err("decode error: no header"))]
    #[case::width_negative(bmp_head(-3, 2), Err("-3x2 pixels"))]
    #[case::width_0(bmp_head(0, 2), Err("0x2 pixels"))]
    #[case::height_0(bmp_head(3, 0), Err("3x0 pixels"))]
    fn bmp_sizes(#[case] b: Vec<u8>, #[case] want: std::result::Result<(u32, u32), &str>) {
        match (bmp_size(&b), want) {
            (Ok(s), Ok(want)) => assert_eq!((s.w, s.h), want),
            (Err(e), Err(want)) => assert!(e.to_string().contains(want), "{e}"),
            (got, want) => panic!("{got:?}, want {want:?}"),
        }
    }
}
