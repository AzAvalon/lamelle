//! The label and macro images a Philips TIFF holds in its XML: base64 JPEG text, read again from
//! the description and decoded each time the image is read.

use std::sync::Arc;

use base64::Engine;

use crate::{
    core::{
        cursor::wide,
        error::{CorruptKind, Error, Result, corrupt},
        io::{Blob, BoxFut},
        source::AssociatedDesc,
    },
    formats::{
        OpenCtx,
        associated::{Made, failed, jpeg_size, made_image, no_scan},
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
    text.ok_or_else(|| Error::NoAssociatedImage(name.into()))
        .and_then(|text| decode_base64(&text, name))
        .and_then(|jpeg| {
            let size = jpeg_size(&jpeg)?.ok_or_else(no_scan)?;
            let tiff = Arc::clone(tiff);
            made_image(
                cx,
                name,
                XmlJpeg { tiff, typ, name },
                wide(jpeg.len()),
                size,
            )
        })
        .unwrap_or_else(|e| failed(name, e))
}

/// The JPEG of an image of the XML: read again from the description each time.
struct XmlJpeg {
    tiff: Arc<Tiff>,
    typ: &'static str,
    name: &'static str,
}

impl Made for XmlJpeg {
    fn jpeg<'a>(&'a self, file: &'a dyn Blob) -> BoxFut<'a, Result<Vec<u8>>> {
        Box::pin(jpeg_of(&self.tiff, file, self.typ, self.name))
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::{
        core::{limits::Limits, task::block_on},
        formats::tiff::testutil::{self, V},
    };

    /// Reads the image `typ` of a one-level file whose XML holds a label of base64 text `data`,
    /// once the open has used all its tag bytes: the reads of an image are not counted in them.
    fn read(data: &str, typ: &'static str) -> Result<Vec<u8>> {
        let xml = format!(
            "<DataObject><Attribute Name=\"PIM_DP_SCANNED_IMAGES\"><Array>\
             <DataObject><Attribute Name=\"PIM_DP_IMAGE_TYPE\">LABELIMAGE</Attribute>\
             <Attribute Name=\"PIM_DP_IMAGE_DATA\">{data}</Attribute></DataObject>\
             </Array></Attribute></DataObject>"
        );
        let (file, tiff) = testutil::open(&[vec![(tag::IMAGE_DESCRIPTION, V::Ascii(xml))]], &[]);
        tiff.charge_tag_bytes(4 * Limits::DEFAULT.tag_bytes.as_bytes())
            .unwrap();
        let image = XmlJpeg {
            tiff: Arc::new(tiff),
            typ,
            name: "label",
        };
        // read twice: an image stays readable however often it is read
        block_on(image.jpeg(&file))?;
        block_on(image.jpeg(&file))
    }

    /// Whitespace in the text is dropped; text that does not decode and an image the XML lacks
    /// are errors of the image.
    #[rstest]
    #[case::spaced(" QU\nJD ", "LABELIMAGE", Ok("ABC"))]
    #[case::not_base64("!!!!", "LABELIMAGE", Err("label: base64: "))]
    #[case::no_such_image("QUJD", "MACROIMAGE", Err("no associated image \"label\""))]
    fn images_of_the_xml(
        #[case] data: &str,
        #[case] typ: &'static str,
        #[case] want: std::result::Result<&str, &str>,
    ) {
        match (read(data, typ), want) {
            (Ok(got), Ok(want)) => assert_eq!(got, want.as_bytes()),
            (Err(e), Err(want)) => assert!(e.to_string().contains(want), "{e}"),
            (got, want) => panic!("{got:?}, want {want:?}"),
        }
    }
}
