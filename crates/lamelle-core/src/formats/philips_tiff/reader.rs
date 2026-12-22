//! The label and macro images a Philips TIFF holds in its XML: base64 JPEG text, read again from
//! the description and decoded each time the image is read.

use std::{ops::Range, sync::Arc};

use base64::Engine;
use bytes::Bytes;
use smallvec::SmallVec;

use crate::{
    codecs::jpeg_header,
    core::{
        error::{CodecName, CorruptKind, Error, Result, corrupt, decode_err},
        geom::{Extent, Grid, Point, Size},
        io::{Access, Blob, BoxFut, Version},
        plan::{PlanError, Tables},
        source::{
            AssociatedDesc, BlobId, ChunkIndex, Codec, FrameRule, JpegColor, Layout, LevelSource,
            Loc, Missing,
        },
    },
    formats::{
        OpenCtx,
        tiff::{Tiff, tag},
        xml::{MAX_XML_NESTING, parse_xml},
    },
};

use super::xml::{attr, image_of_type};

/// A label or macro image of the XML: its `PIM_DP_IMAGE_DATA` text, `None` when the element
/// holds none (listed, and read as no such image).
pub(super) struct XmlImage {
    pub name: &'static str,
    /// `LABELIMAGE` or `MACROIMAGE`.
    pub typ: &'static str,
    pub text: Option<String>,
}

/// The JPEG of base64 `text` (whitespace dropped) of the image `name`.
fn decode_base64(text: &str, name: &str) -> Result<Vec<u8>> {
    let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(clean)
        .map_err(|e| corrupt(CorruptKind::Other, format!("{name}: base64: {e}")))
}

/// The JPEG of image `typ` of the XML in the first directory's description, read and parsed
/// again on each read of the image.
async fn jpeg_of(tiff: &Tiff, file: &dyn Blob, typ: &str, name: &str) -> Result<Vec<u8>> {
    let first = tiff
        .ifds
        .first()
        .ok_or_else(|| corrupt(CorruptKind::Other, "TIFF without images"))?;
    let xml = tiff
        .string_after_open(file, first, tag::IMAGE_DESCRIPTION)
        .await?
        .unwrap_or_default();
    let doc = parse_xml(&xml, "Philips XML", MAX_XML_NESTING, Default::default())?;
    let b64 = image_of_type(doc.root_element(), typ)
        .and_then(|o| attr(o, "PIM_DP_IMAGE_DATA"))
        .and_then(|a| a.text())
        .ok_or_else(|| Error::NoAssociatedImage(name.into()))?;
    decode_base64(b64, name)
}

/// The associated image `img`: its JPEG decoded once here for its size, then read again each
/// time the image is read. An image that cannot be read (no text, base64 that does not decode,
/// not a JPEG, a frame of width or height 0) is listed with no pixels, and its error is
/// returned when it is read.
pub(super) fn xml_image(cx: &OpenCtx<'_>, tiff: &Arc<Tiff>, img: XmlImage) -> AssociatedDesc {
    let XmlImage { name, typ, text } = img;
    let found = text
        .ok_or_else(|| Error::NoAssociatedImage(name.into()))
        .and_then(|t| decode_base64(&t, name))
        .and_then(|jpeg| {
            let h = jpeg_header(&jpeg)?.ok_or_else(|| {
                decode_err(CodecName::Jpeg, "JPEG: the stream ends before its scan")
            })?;
            // a frame of width or height 0 (a DNL height, or damaged) has no pixels to decode:
            // a header failure, as both JPEG back-ends refuse it
            if h.width == 0 || h.height == 0 {
                return Err(decode_err(
                    CodecName::Jpeg,
                    format!("JPEG: a frame of {}x{} pixels", h.width, h.height),
                ));
            }
            Ok((
                jpeg.len() as u64,
                Size {
                    w: h.width,
                    h: h.height,
                },
            ))
        });
    let made = found.and_then(|(len, size)| {
        let tiff = Arc::clone(tiff);
        let blob = cx.derive(cx.main(), |file| {
            Arc::new(XmlJpeg {
                file,
                tiff,
                typ,
                name,
                len,
            })
        })?;
        Ok((blob, len, size))
    });
    let (index, size): (Arc<dyn ChunkIndex>, Size) = match made {
        Ok((blob, len, size)) => (Arc::new(Whole { blob, len, size }), size),
        Err(e) => (Arc::new(Broken(Arc::new(e))), Size { w: 0, h: 0 }),
    };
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
                index,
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
    }
}

/// The JPEG of an image of the XML, `len` bytes: read again from the description each time.
struct XmlJpeg {
    file: Arc<dyn Blob>,
    tiff: Arc<Tiff>,
    typ: &'static str,
    name: &'static str,
    len: u64,
}

impl Blob for XmlJpeg {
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
            let jpeg = jpeg_of(&self.tiff, self.file.as_ref(), self.typ, self.name).await?;
            let bytes = Bytes::from(jpeg);
            if bytes.len() as u64 != self.len {
                return Err(corrupt(
                    CorruptKind::Other,
                    format!(
                        "Philips TIFF: the {} image decodes to another length than at open",
                        self.name
                    ),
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

/// The index of an image that could not be read at open: its error, every time.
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

#[cfg(test)]
mod tests {
    use std::slice;

    use super::*;
    use crate::{
        core::{limits::Limits, task::block_on},
        formats::tiff::testutil::{self, V},
    };

    /// A one-level file whose description is `xml`, and the blob of its image `typ`.
    fn xml_jpeg(xml: &str, typ: &'static str, len: u64) -> XmlJpeg {
        let (file, tiff) =
            testutil::open(&[vec![(tag::IMAGE_DESCRIPTION, V::Ascii(xml.into()))]], &[]);
        XmlJpeg {
            file: Arc::new(file) as Arc<dyn Blob>,
            tiff: Arc::new(tiff),
            typ,
            name: "label",
            len,
        }
    }

    fn label(data: &str) -> String {
        format!(
            "<DataObject><Attribute Name=\"PIM_DP_SCANNED_IMAGES\"><Array>\
             <DataObject><Attribute Name=\"PIM_DP_IMAGE_TYPE\">LABELIMAGE</Attribute>\
             <Attribute Name=\"PIM_DP_IMAGE_DATA\">{data}</Attribute></DataObject>\
             </Array></Attribute></DataObject>"
        )
    }

    /// Base64 that does not decode, bytes that are not a JPEG, image
    /// types the XML lacks; whitespace in the text dropped.
    #[test]
    fn images_of_the_xml_are_read_again_when_read() {
        let b = xml_jpeg(&label(" QU\nJD "), "LABELIMAGE", 3);
        let got = block_on(b.get(&[0..1, 1..3], Access::Tiles)).unwrap();
        assert_eq!(got, [&b"A"[..], b"BC"]);
        assert!(block_on(b.get(&[], Access::Tiles)).unwrap().is_empty());
        assert_eq!(b.try_get(0..1), None);
        let first = 0..1;
        let e = block_on(
            xml_jpeg(&label("!!!!"), "LABELIMAGE", 3).get(slice::from_ref(&first), Access::Tiles),
        )
        .unwrap_err();
        assert!(e.to_string().contains("label: base64: "), "{e}");
        assert!(matches!(e, Error::Corrupt(_)), "{e:?}");
        let e = block_on(
            xml_jpeg(&label("QUJD"), "MACROIMAGE", 3).get(slice::from_ref(&first), Access::Tiles),
        )
        .unwrap_err();
        assert!(
            matches!(e, Error::NoAssociatedImage(ref n) if n == "label"),
            "{e:?}"
        );
        // another length than at open, a range past the end
        let e = block_on(
            xml_jpeg(&label("QUJD"), "LABELIMAGE", 4).get(slice::from_ref(&first), Access::Tiles),
        )
        .unwrap_err();
        assert!(e.to_string().contains("another length"), "{e}");
        let past = 2..4;
        let e = block_on(
            xml_jpeg(&label("QUJD"), "LABELIMAGE", 3).get(slice::from_ref(&past), Access::Tiles),
        )
        .unwrap_err();
        assert!(e.to_string().contains("of an image of 3 bytes"), "{e}");
    }

    /// An image of the XML stays readable however often it is read: its reads are not counted
    /// in the tag bytes of the open, here all used.
    #[test]
    fn images_of_the_xml_stay_readable_once_the_open_used_its_tag_bytes() {
        let b = xml_jpeg(&label("QUJD"), "LABELIMAGE", 3);
        b.tiff
            .charge_tag_bytes(4 * Limits::DEFAULT.tag_bytes.as_bytes())
            .unwrap();
        for _ in 0..2 {
            let whole = 0..3;
            let got = block_on(b.get(slice::from_ref(&whole), Access::Tiles)).unwrap();
            assert_eq!(got, [&b"ABC"[..]]);
        }
    }
}
