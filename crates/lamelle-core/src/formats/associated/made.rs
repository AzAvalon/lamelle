//! An associated image whose JPEG is not stored as such: made from the file at each read (the
//! base64 text of an XML header, decoded).

use std::{ops::Range, sync::Arc};

use bytes::Bytes;

use crate::{
    core::{
        error::{CorruptKind, Result, corrupt},
        geom::Size,
        io::{Access, Blob, BoxFut, Version},
        source::AssociatedDesc,
    },
    formats::OpenCtx,
};

use super::image::whole_jpeg;

/// The JPEG of an associated image, made from the main file of its slide.
pub(crate) trait Made: Send + Sync + 'static {
    fn jpeg<'a>(&'a self, file: &'a dyn Blob) -> BoxFut<'a, Result<Vec<u8>>>;
}

/// The associated image `name`: the JPEG `made` gives, `len` bytes and `size` pixels, made again
/// each time the image is read.
pub(crate) fn made_image(
    cx: &OpenCtx<'_>,
    name: &str,
    made: impl Made,
    len: u64,
    size: Size,
) -> Result<AssociatedDesc> {
    let blob = cx.derive(cx.main(), |file| Arc::new(MadeBlob { file, len, made }))?;
    Ok(whole_jpeg(name, blob, 0..len, size))
}

struct MadeBlob<M> {
    file: Arc<dyn Blob>,
    len: u64,
    made: M,
}

impl<M: Made> Blob for MadeBlob<M> {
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
            let bytes = Bytes::from(self.made.jpeg(self.file.as_ref()).await?);
            if bytes.len() as u64 != self.len {
                return Err(corrupt(
                    CorruptKind::Other,
                    format!(
                        "an associated image of {} bytes, {} when the slide opened",
                        bytes.len(),
                        self.len
                    ),
                ));
            }
            let part = |r: &Range<u64>| match (usize::try_from(r.start), usize::try_from(r.end)) {
                (Ok(a), Ok(b)) if a <= b && b <= bytes.len() => Ok(bytes.slice(a..b)),
                _ => Err(corrupt(
                    CorruptKind::OutOfRange,
                    format!("range {r:?} of an image of {} bytes", self.len),
                )),
            };
            ranges.iter().map(part).collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::slice;

    use rstest::rstest;

    use super::*;
    use crate::core::{io::MemBlob, task::block_on};

    /// Gives the bytes of the file itself.
    struct Copy;

    impl Made for Copy {
        fn jpeg<'a>(&'a self, file: &'a dyn Blob) -> BoxFut<'a, Result<Vec<u8>>> {
            Box::pin(async move { Ok(file.try_get(0..file.len()).unwrap().to_vec()) })
        }
    }

    fn blob(len: u64) -> MadeBlob<Copy> {
        MadeBlob {
            file: Arc::new(MemBlob::new(b"ABC".to_vec())),
            len,
            made: Copy,
        }
    }

    #[test]
    fn ranges_of_the_made_bytes() {
        let b = blob(3);
        let got = block_on(b.get(&[0..1, 1..3], Access::Tiles)).unwrap();
        assert_eq!(got, [&b"A"[..], b"BC"]);
        assert!(block_on(b.get(&[], Access::Tiles)).unwrap().is_empty());
        // nothing is at hand before it is made
        assert_eq!(b.try_get(0..1), None);
    }

    #[rstest]
    #[case::another_length(4, 0..1, "4 when the slide opened")]
    #[case::past_the_end(3, 2..4, "of an image of 3 bytes")]
    #[case::reversed(3, Range { start: 2, end: 1 }, "of an image of 3 bytes")]
    fn refused(#[case] len: u64, #[case] range: Range<u64>, #[case] why: &str) {
        let e = block_on(blob(len).get(slice::from_ref(&range), Access::Tiles)).unwrap_err();
        assert!(e.to_string().contains(why), "{e}");
    }
}
