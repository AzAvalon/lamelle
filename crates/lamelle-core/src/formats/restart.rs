//! What NDPI and VMS share: JPEG images cut by restart markers, whose blocks of segments are
//! the chunks of a level ([`RestartJpeg`]), and whole JPEG images read as associated images
//! (MIRAX's may also be PNG or BMP).

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use smallvec::SmallVec;

use crate::{
    codecs::{JpegHeader, jpeg_header},
    core::{
        cursor::wide,
        error::{CodecName, CorruptKind, Error, Limit, Result, corrupt, decode_err, exceeded},
        geom::{Extent, Grid, Point, Size},
        io::Access,
        plan::{PlanError, Tables},
        source::{
            AssociatedDesc, BlobId, ChunkIndex, Codec, FrameRule, JpegColor, Layout, LevelSource,
            Loc, Missing, RestartJpeg,
        },
    },
    formats::OpenCtx,
};

/// The codec of a level whose chunks are blocks of `h`'s restart segments, each `segment`
/// pixels, decoded at 1/2^`shift`. `header` is the image's header, SOI to the end of SOS.
pub(crate) fn restart_codec(
    header: Bytes,
    h: &JpegHeader,
    segment: Size,
    ends_marked: bool,
    shift: u8,
) -> Codec {
    Codec::RestartJpeg(Arc::new(RestartJpeg {
        header,
        sof: h.sof,
        segment,
        ends_marked,
        shift,
    }))
}

/// The first read of the header of an associated JPEG, made four times longer each round until
/// the header ends. No fixed cap: the header is bounded by the image's own bytes, which a read
/// of the image fetches whole, so within `Limits::tile_bytes` already (a fixed 16 MiB cap
/// would fail images that decode).
const FIRST_HEADER_READ: u64 = 64 << 10;

/// The associated image `name`: the whole JPEG at `range` of `blob`, decoded each time it is
/// read. The open reads its header for the size, at most its first `tile_bytes` (past that,
/// its reads fail on the limit before any fetch). A JPEG that is damaged, or not in the file,
/// does not fail the open, as these images are decoded only when asked: it is
/// listed, empty, and reading it gives its error. A limit or a failed fetch is the open's own
/// failure.
pub(crate) async fn jpeg_image(
    cx: &OpenCtx<'_>,
    name: &str,
    blob: BlobId,
    range: Range<u64>,
) -> Result<AssociatedDesc> {
    match jpeg_size(cx, blob, &range).await {
        Ok(size) => Ok(whole(name, blob, range, size)),
        Err(e @ (Error::Corrupt(_) | Error::Decode { .. })) => Ok(failed(name, e)),
        Err(e) => Err(e),
    }
}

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
            WholeFormat::Jpeg => whole_jpeg(),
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
    let extent = Extent { w: 0, h: 0 };
    let size = Size { w: 0, h: 0 };
    AssociatedDesc {
        name: name.to_string(),
        source: LevelSource {
            extent,
            downsample: 1.0,
            tile_hint: size,
            layout: Layout::Grid {
                grid: Grid {
                    extent,
                    tile: size,
                    origin: Point::default(),
                    clipped_edge: true,
                },
                index: Arc::new(SizedOnRead {
                    format,
                    blob,
                    range,
                    tile_bytes,
                }),
            },
            codecs: SmallVec::from_buf([format.codec()]),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        },
    }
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
    /// The frame size the header declares. A JPEG as [`jpeg_size`]: [`FIRST_HEADER_READ`]
    /// bytes of the start, four times more each round until the header ends, at most the
    /// whole image. A PNG or BMP header has a fixed length: one read.
    /// An image past `tile_bytes` fails here, before any fetch: its read would fetch it whole.
    fn size(&self, t: &Tables<'_>) -> std::result::Result<Size, PlanError> {
        let Range { start, end: stop } = self.range;
        if start > stop {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                format!("image at {start}..{stop}"),
            )));
        }
        let len = stop - start;
        if len > self.tile_bytes {
            return Err(PlanError::Fail(exceeded(
                Limit::TileBytes,
                len,
                self.tile_bytes,
            )));
        }
        let fixed =
            |n: u64, parse: fn(&[u8]) -> Result<Size>| -> std::result::Result<Size, PlanError> {
                let b = t.bytes(self.blob, start..start.saturating_add(n).min(stop))?;
                parse(&b).map_err(PlanError::Fail)
            };
        match self.format {
            WholeFormat::Jpeg => {}
            WholeFormat::Png => return fixed(PNG_HEADER, png_size),
            WholeFormat::Bmp => return fixed(BMP_HEADER, bmp_size),
        }
        let mut want = FIRST_HEADER_READ;
        // each round asks only for the bytes past the last one's: a long read is not kept by
        // the store, and the earlier rounds' bytes are pinned by the read
        let mut b = Bytes::new();
        loop {
            let end = start.saturating_add(want).min(stop);
            let at = start.saturating_add(wide(b.len()));
            b = joined(b, t.bytes(self.blob, at..end)?);
            match jpeg_header(&b).map_err(PlanError::Fail)? {
                Some(h) => {
                    return Ok(Size {
                        w: h.width,
                        h: h.height,
                    });
                }
                None if end < stop => want = want.saturating_mul(4),
                None => {
                    return Err(PlanError::Fail(corrupt(
                        CorruptKind::Truncated,
                        "JPEG: no scan",
                    )));
                }
            }
        }
    }
}

impl ChunkIndex for SizedOnRead {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        let size = self.size(t)?;
        for &c in chunks {
            out.push((c == 0).then(|| {
                let mut ranges = SmallVec::new();
                ranges.push(self.range.clone());
                Loc {
                    blob: self.blob,
                    ranges,
                    codec: 0,
                    size,
                }
            }));
        }
        Ok(())
    }
}

/// The frame size a JPEG at `range` declares: its start read, more of it until the header
/// ends, at most the image's first `tile_bytes` (an image longer than that cannot be read: it
/// is listed with its size, and its reads fail on the limit before they fetch it).
async fn jpeg_size(cx: &OpenCtx<'_>, blob: BlobId, range: &Range<u64>) -> Result<Size> {
    let len = cx.blob(blob)?.len();
    if range.start > range.end || range.end > len {
        return Err(corrupt(
            CorruptKind::OutOfRange,
            format!(
                "JPEG at {}..{} past the end of a file of {len} bytes",
                range.start, range.end
            ),
        ));
    }
    let stop = range.end.min(
        range
            .start
            .saturating_add(cx.limits().tile_bytes.as_bytes()),
    );
    let mut want = FIRST_HEADER_READ;
    // each round reads only the bytes past the last one's: a long read is not kept by the
    // store
    let mut b = Bytes::new();
    loop {
        let end = range.start.saturating_add(want).min(stop);
        let at = range.start.saturating_add(wide(b.len()));
        b = joined(b, cx.read(blob, at..end).await?);
        match jpeg_header(&b)? {
            // a frame of width or height 0 (a DNL height, or damaged) has no pixels to decode:
            // a header failure, as both JPEG back-ends refuse it
            Some(h) if h.width == 0 || h.height == 0 => {
                return Err(decode_err(
                    CodecName::Jpeg,
                    format!("JPEG: a frame of {}x{} pixels", h.width, h.height),
                ));
            }
            Some(h) => {
                return Ok(Size {
                    w: h.width,
                    h: h.height,
                });
            }
            None if end < stop => want = want.saturating_mul(4),
            None => return Err(corrupt(CorruptKind::Truncated, "JPEG: no scan")),
        }
    }
}

/// The bytes of `a` then `b`: `b` itself when `a` is empty (no copy).
fn joined(a: Bytes, b: Bytes) -> Bytes {
    if a.is_empty() {
        return b;
    }
    let mut v = Vec::with_capacity(a.len().saturating_add(b.len()));
    v.extend_from_slice(&a);
    v.extend_from_slice(&b);
    Bytes::from(v)
}

/// An associated image of one JPEG chunk.
fn whole(name: &str, blob: BlobId, range: Range<u64>, size: Size) -> AssociatedDesc {
    let extent = Extent {
        w: u64::from(size.w),
        h: u64::from(size.h),
    };
    AssociatedDesc {
        name: name.to_string(),
        source: LevelSource {
            extent,
            downsample: 1.0,
            tile_hint: size,
            layout: Layout::Grid {
                grid: Grid {
                    extent,
                    tile: size,
                    origin: Point::default(),
                    clipped_edge: true,
                },
                index: Arc::new(Whole { blob, range, size }),
            },
            codecs: SmallVec::from_buf([whole_jpeg()]),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        },
    }
}

/// The codec of a whole JPEG image: one frame of exactly the size its header gives.
fn whole_jpeg() -> Codec {
    Codec::Jpeg {
        tables: None,
        color: JpegColor::Auto,
        invert: false,
        frame: FrameRule::Exact,
        overwritten_absent: false,
    }
}

/// The one chunk of an associated image.
struct Whole {
    blob: BlobId,
    range: Range<u64>,
    size: Size,
}

impl ChunkIndex for Whole {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        for &c in chunks {
            out.push((c == 0).then(|| {
                let mut ranges = SmallVec::new();
                ranges.push(self.range.clone());
                Loc {
                    blob: self.blob,
                    ranges,
                    codec: 0,
                    size: self.size,
                }
            }));
        }
        Ok(())
    }
}

/// An associated image that could not be read at open: no pixels, and its error when read
/// (as a damaged file).
pub(crate) fn broken(name: &str, why: &Error) -> AssociatedDesc {
    failed(name, corrupt(CorruptKind::Other, why.to_string()))
}

/// An associated image that could not be read at open: no pixels, and `why`, of its own kind,
/// when read.
pub(crate) fn failed(name: &str, why: Error) -> AssociatedDesc {
    let extent = Extent { w: 0, h: 0 };
    let size = Size { w: 0, h: 0 };
    AssociatedDesc {
        name: name.to_string(),
        source: LevelSource {
            extent,
            downsample: 1.0,
            tile_hint: size,
            layout: Layout::Grid {
                grid: Grid {
                    extent,
                    tile: size,
                    origin: Point::default(),
                    clipped_edge: true,
                },
                index: Arc::new(Broken(Arc::new(why))),
            },
            codecs: SmallVec::new(),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        },
    }
}

/// The index of an image that could not be read at open: its error, of its own kind, every
/// time.
struct Broken(Arc<Error>);

impl ChunkIndex for Broken {
    fn locate_many(
        &self,
        _: &[u64],
        _: &Tables<'_>,
        _: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        Err(PlanError::Fail(Error::Shared(Arc::clone(&self.0))))
    }
}

/// Associated JPEGs whose frame declares a side of 0, for the drivers' tests.
#[cfg(test)]
pub(crate) mod frame_0 {
    use crate::formats::stored::Stored;
    use crate::{
        api::Slide,
        core::error::{CodecName, Error, ErrorKind},
    };

    /// The frames tried: height 0 (a DNL height, or damaged), width 0, both.
    pub(crate) const SIDES: [(u16, u16); 3] = [(24, 0), (0, 16), (0, 0)];

    /// `jpeg` with its frame header declaring `w` x `h`.
    pub(crate) fn with_frame(jpeg: &[u8], w: u16, h: u16) -> Vec<u8> {
        let sof = crate::codecs::jpeg_header(jpeg).unwrap().unwrap().sof;
        let mut j = jpeg.to_vec();
        // SOF: marker, length (2), precision (1), height (2), width (2)
        j[sof + 5..sof + 7].copy_from_slice(&h.to_be_bytes());
        j[sof + 7..sof + 9].copy_from_slice(&w.to_be_bytes());
        j
    }

    fn unshared(e: &Error) -> &Error {
        match e {
            Error::Shared(inner) => unshared(inner),
            e => e,
        }
    }

    /// The associated image `name` of `got` is listed with size 0 under the recorded names,
    /// and each read fails with a JPEG decode error, as recorded.
    pub(crate) fn check(got: &Slide, gold: &Stored, name: &str, what: &str) {
        let mut names: Vec<String> = got.associated().iter().map(|a| a.name.clone()).collect();
        let mut gold_names = gold.associated_images().to_vec();
        names.sort();
        gold_names.sort();
        assert_eq!(names, gold_names, "{what}");
        let a = got
            .associated()
            .iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("{what}: no {name}"));
        let listed = (a.width, a.height);
        for _ in 0..2 {
            let e = got.read_associated(name).map(drop).unwrap_err();
            assert!(
                matches!(
                    unshared(&e),
                    Error::Decode {
                        codec: CodecName::Jpeg,
                        ..
                    }
                ),
                "{what}: {e:?}"
            );
            assert_eq!(e.kind(), ErrorKind::BadInput, "{what}");
        }
        assert_eq!(listed, (0, 0), "{what}: {name} listed");
        let o = gold.read_associated_image(name).map(drop).unwrap_err();
        assert!(o.is("Decode/Jpeg"), "{what}: golden {o:?}");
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
