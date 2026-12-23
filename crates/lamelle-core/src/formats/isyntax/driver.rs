//! The iSyntax driver: detection by the head of the file, levels synthesized from the
//! codeblocks, data regions from the scan envelopes, the label and macro images.

use std::sync::Arc;

use bytes::Bytes;

use crate::{
    core::{
        error::{Limit, Result},
        geom::{Extent, Region, Size},
        io::{Access, Blob, BoxFut, ProfileId},
        plan::{PlanError, Tables},
        source::{AssociatedDesc, Container, DataRegions, Layout, LevelSource, Missing, Vendor},
    },
    formats::{
        Format, FormatInfo, OpenCtx, Paths, Probe, SlideParts,
        associated::{Made, jpeg_size, listed, made_image, no_scan},
    },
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

impl Format for Isyntax {
    const INFO: FormatInfo = FormatInfo {
        name: "isyntax",
        container: Container::Isyntax,
        vendor: Some(Vendor::Philips),
        flavor: "philips",
        profile: ProfileId::ISYNTAX,
        paths: Paths::Single(&["isyntax", "i2syntax"]),
        samples: &[("isyntax", "s.isyntax", &["s.isyntax"])],
    };
    type Found = ();

    async fn probe(p: &Probe<'_>) -> Result<Option<()>> {
        Ok(detect(p.head()).then_some(()))
    }

    async fn open(cx: &OpenCtx<'_>, (): ()) -> Result<SlideParts> {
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
        let associated = header
            .associated
            .iter()
            .map(|(name, text)| listed(name, associated_image(cx, name, text.clone())))
            .collect::<Result<_>>()?;
        let props = header.properties.clone();
        Ok(SlideParts {
            properties: props,
            levels,
            associated,
            icc: None,
        })
    }
}

/// A label or macro image: base64 JPEG text in the header, kept from the header read. The open
/// decodes the start of the text, up to the JPEG's scan, for the image's size; the whole is
/// decoded each time the image is read.
fn associated_image(cx: &OpenCtx<'_>, name: &str, text: Bytes) -> Result<AssociatedDesc> {
    let len = b64_len(&text)?;
    let size = base64_jpeg_size(&text)?;
    made_image(cx, name, Base64(text), len, size)
}

/// The size a JPEG held as base64 text declares: the start of the text decoded, more of it
/// until the header ends.
fn base64_jpeg_size(text: &[u8]) -> Result<Size> {
    let mut want = 64 << 10;
    loop {
        let (head, whole) = b64_head(text, want)?;
        match jpeg_size(&head)? {
            Some(size) => return Ok(size),
            None if whole => return Err(no_scan()),
            None => want = want.saturating_mul(4),
        }
    }
}

/// An image held as base64 text in the header.
struct Base64(Bytes);

impl Made for Base64 {
    fn jpeg<'a>(&'a self, _: &'a dyn Blob) -> BoxFut<'a, Result<Vec<u8>>> {
        Box::pin(async { b64_bytes(&self.0) })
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
    use super::{super::testutil::enc, *};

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
        let size = base64_jpeg_size(&text).unwrap();
        assert_eq!((size.w, size.h), (24, 16));
        // the end of the text is not decoded: what is there does not matter to the size
        text.extend(b"QQ==QQ==");
        assert!(b64_bytes(&text).is_err());
        assert_eq!(base64_jpeg_size(&text).unwrap().w, 24);
        // a header that never reaches its scan
        let e = base64_jpeg_size(enc(&head).as_bytes()).unwrap_err();
        assert!(e.to_string().contains("no scan"), "{e}");
    }
}
