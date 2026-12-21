//! The iSyntax driver: detection by the head of the file, levels synthesized from the
//! codeblocks, data regions from the scan envelopes, the label and macro images.

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use smallvec::SmallVec;

use crate::{
    codecs::jpeg_header,
    core::{
        error::{CodecName, CorruptKind, Error, Limit, Result, corrupt, decode_err},
        geom::{Extent, Grid, Point, Region, Size},
        io::{Access, Blob, BoxFut, ProfileId, Version},
        pixel::SampleLayout,
        plan::{PlanError, Tables},
        source::{
            AssociatedDesc, BlobId, ChunkIndex, Codec, Container, DataRegions, FrameRule,
            ImageDesc, JpegColor, Layout, LevelSource, Loc, Metadata, Missing, Plane, Vendor,
        },
    },
    formats::{Driver, Hit, OpenCtx, Probe, SlideParts, background, bounds, mpp},
};

use super::{
    codeblocks::T,
    envelopes,
    header::{b64_bytes, b64_head, b64_len, detect, parse},
    pyramid::{IsyntaxLevel, MAX_CODEBLOCK, codecs},
    reader::Header,
};

/// iSyntax files, told by the head of their XML header.
pub(in crate::formats) struct Isyntax;

impl Driver for Isyntax {
    fn container(&self) -> Container {
        Container::Isyntax
    }

    fn name(&self) -> &'static str {
        "isyntax"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            Ok(detect(p.head()).then(|| Hit {
                profile: ProfileId::ISYNTAX,
                state: Box::new(()),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, _hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(open(cx))
    }
}

async fn open(cx: &OpenCtx<'_>) -> Result<SlideParts> {
    let main = cx.main();
    let blob = cx.blob(main)?;
    let header = Arc::new(parse(blob.as_ref()).await?);
    let max_codeblock = MAX_CODEBLOCK.min(cx.limits().tile_bytes.as_bytes());
    let levels = header
        .dims
        .iter()
        .enumerate()
        .map(|(s, &(w, h))| {
            // at most 16 levels (the header parse refuses more)
            let scale = s as u32;
            LevelSource {
                extent: Extent { w, h },
                downsample: (1u64 << s) as f64,
                tile_hint: Size {
                    w: T as u32,
                    h: T as u32,
                },
                layout: Layout::Derived(Arc::new(IsyntaxLevel {
                    header: Arc::clone(&header),
                    s: scale,
                    blob: main,
                    max_codeblock,
                })),
                codecs: codecs(header.version),
                missing: Missing::Background,
                access: Access::Tiles,
                regions: (!header.envelopes.is_empty()).then(|| {
                    Arc::new(Envelopes {
                        header: Arc::clone(&header),
                        level: scale,
                    }) as Arc<dyn DataRegions>
                }),
            }
        })
        .collect();
    // the label and macro text is kept from the header read for the life of the slide: bytes
    // of the slide held from its open, as the tables MRXS builds at open, charged to the
    // slide's `tile_table_bytes`
    let kept = header
        .associated
        .iter()
        .fold(0u64, |n, (_, text)| n.saturating_add(text.len() as u64));
    cx.limits().within(Limit::TileTableBytes, kept)?;
    // a damaged label or macro does not fail the open, as they are decoded only
    // when asked: it is listed, empty, and reading it gives its error. A limit or a failed
    // fetch is the open's own failure.
    let mut associated = Vec::new();
    for (name, text) in &header.associated {
        let image = associated_image(cx, name, text.clone());
        associated.push(match image {
            Ok(image) => image,
            Err(e @ (Error::Corrupt(_) | Error::Decode { .. } | Error::Unsupported { .. })) => {
                broken(name, e)
            }
            Err(e) => return Err(e),
        });
    }
    let props = header.properties.clone();
    let bg = background(&props);
    Ok(SlideParts {
        meta: Metadata {
            container: Container::Isyntax,
            vendor: Some(Vendor::Philips),
            flavor: "philips",
            mpp: mpp(&props),
            objective_power: None,
            bounds: bounds(&props),
            background: bg,
        },
        properties: props,
        images: vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: bg,
            levels,
        }],
        associated,
        icc: None,
    })
}

/// A label or macro image: base64 JPEG text in the header, kept from the header read. The open
/// decodes the start of the text, up to the JPEG's scan, for the image's size; the whole is
/// decoded each time the image is read.
fn associated_image(cx: &OpenCtx<'_>, name: &str, text: Bytes) -> Result<AssociatedDesc> {
    let main = cx.main();
    let len = b64_len(&text)?;
    let size = jpeg_size(&text, name)?;
    let blob = cx.derive(main, |file| Arc::new(Base64Blob { file, text, len }))?;
    let extent = Extent {
        w: u64::from(size.w),
        h: u64::from(size.h),
    };
    Ok(AssociatedDesc {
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
                index: Arc::new(Whole { blob, len, size }),
            },
            codecs: SmallVec::from_buf([Codec::Jpeg {
                tables: None,
                color: JpegColor::Auto,
                invert: false,
                frame: FrameRule::Within(size),
                overwritten_absent: false,
            }]),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        },
    })
}

/// The size a JPEG held as base64 text declares: the start of the text decoded, more of it
/// until the header ends.
fn jpeg_size(text: &[u8], name: &str) -> Result<Size> {
    let mut want = 64 * 1024;
    loop {
        let (head, whole) = b64_head(text, want)?;
        match jpeg_header(&head)? {
            // a frame of width or height 0 (a DNL height, or damaged) has no pixels to decode:
            // a header failure, as both JPEG back-ends refuse it
            Some(h) if h.width == 0 || h.height == 0 => {
                return Err(decode_err(
                    CodecName::Jpeg,
                    format!(
                        "JPEG: {name} has a frame of {}x{} pixels",
                        h.width, h.height
                    ),
                ));
            }
            Some(h) => {
                return Ok(Size {
                    w: h.width,
                    h: h.height,
                });
            }
            None if whole => {
                return Err(corrupt(
                    CorruptKind::Other,
                    format!("iSyntax: {name} is not a JPEG"),
                ));
            }
            None => want = want.saturating_mul(4),
        }
    }
}

/// An image held as base64 text in the header of `file`, `len` bytes once decoded: decoded
/// whole each time it is read.
struct Base64Blob {
    file: Arc<dyn Blob>,
    text: Bytes,
    len: u64,
}

impl Blob for Base64Blob {
    fn len(&self) -> u64 {
        self.len
    }

    fn version(&self) -> Option<Version> {
        self.file.version()
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            if ranges.is_empty() {
                return Ok(Vec::new());
            }
            let raw = &self.text;
            let bytes = Bytes::from(b64_bytes(raw)?);
            if bytes.len() as u64 != self.len {
                return Err(corrupt(
                    CorruptKind::Other,
                    "iSyntax: an associated image decodes to another length than at open",
                ));
            }
            ranges
                .iter()
                .map(
                    |r| match (usize::try_from(r.start), usize::try_from(r.end)) {
                        (Ok(a), Ok(b)) if a <= b && b <= bytes.len() => Ok(bytes.slice(a..b)),
                        _ => Err(corrupt(
                            CorruptKind::OutOfRange,
                            format!("range {r:?} of an image of {} bytes", self.len),
                        )),
                    },
                )
                .collect()
        })
    }
}

/// An associated image that could not be read at open: no pixels, and its error when read.
fn broken(name: &str, why: Error) -> AssociatedDesc {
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

/// One chunk: all of a blob.
struct Whole {
    blob: BlobId,
    len: u64,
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
                ranges.push(0..self.len);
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

/// The scan envelopes of a level, moved from SDK pixels to the level's (its pixel 0 is the
/// first of its valid range).
struct Envelopes {
    header: Arc<Header>,
    level: u32,
}

impl DataRegions for Envelopes {
    fn regions(&self, _: &Tables<'_>) -> std::result::Result<Vec<Region>, PlanError> {
        let start = self
            .header
            .starts
            .get(self.level as usize)
            .copied()
            .unwrap_or(0);
        Ok(envelopes::regions(&self.header.envelopes, self.level)
            .into_iter()
            .map(|r| Region {
                x: r.x - start,
                y: r.y - start,
                ..r
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::slice;

    use crate::core::{io::MemBlob, task::block_on};

    use super::{super::testutil::enc, *};

    fn blob(text: &str, len: u64) -> Base64Blob {
        let file: Arc<dyn Blob> = Arc::new(MemBlob::new(Bytes::from(format!("<x>{text}</x>"))));
        let text = Bytes::copy_from_slice(text.as_bytes());
        Base64Blob { file, text, len }
    }

    #[test]
    fn a_base64_blob_decodes_when_read() {
        let b = blob("QUJD REVG", 6);
        let got = block_on(b.get(&[0..2, 3..6, 6..6], Access::Tiles)).unwrap();
        assert_eq!(got, [&b"AB"[..], b"DEF", b""]);
        assert!(block_on(b.get(&[], Access::Tiles)).unwrap().is_empty());
        assert_eq!(b.try_get(0..1), None);
    }

    #[test]
    fn a_base64_blob_refuses_what_it_cannot_answer() {
        // the text decodes to another length than the open found
        let first = 0..1;
        let e = block_on(blob("QUJD", 4).get(slice::from_ref(&first), Access::Tiles)).unwrap_err();
        assert!(e.to_string().contains("another length"), "{e}");
        // the text does not decode
        let e =
            block_on(blob("QQ==QUJD", 1).get(slice::from_ref(&first), Access::Tiles)).unwrap_err();
        assert!(e.to_string().contains("iSyntax base64"), "{e}");
        // a range past the end
        for (a, b) in [(0, 4), (2, 1)] {
            let r = a..b;
            let e = block_on(blob("QUJD", 3).get(slice::from_ref(&r), Access::Tiles)).unwrap_err();
            assert!(
                e.to_string().contains("of an image of 3 bytes"),
                "{r:?}: {e}"
            );
        }
    }

    #[test]
    fn a_jpeg_size_reads_only_the_header() {
        // a JPEG whose scan starts past the first 64 KiB of decoded bytes (two large APP
        // segments), followed by 200 KiB of scan data that the size never needs
        let mut head = vec![0xff, 0xd8];
        for _ in 0..2 {
            head.extend([0xff, 0xe1, 0xff, 0xff]);
            head.extend(std::iter::repeat_n(0u8, 0xfffd));
        }
        head.extend([0xff, 0xc0, 0, 11, 8, 0, 16, 0, 24, 1, 1, 0x11, 0]);
        let mut jpeg = head.clone();
        jpeg.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
        jpeg.extend(std::iter::repeat_n(0u8, 200 << 10));
        let mut text = enc(&jpeg).into_bytes();
        let size = jpeg_size(&text, "label").unwrap();
        assert_eq!((size.w, size.h), (24, 16));
        // the end of the text is not decoded: what is there does not matter to the size
        text.extend(b"QQ==QQ==");
        assert!(b64_bytes(&text).is_err());
        assert_eq!(jpeg_size(&text, "label").unwrap().w, 24);
        // a header that never reaches its scan
        let e = jpeg_size(enc(&head).as_bytes(), "macro").unwrap_err();
        assert!(
            e.to_string().contains("iSyntax: macro is not a JPEG"),
            "{e}"
        );
    }
}
