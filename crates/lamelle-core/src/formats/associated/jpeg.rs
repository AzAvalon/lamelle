//! An associated image that is one JPEG of a file, sized from its header.

use std::ops::Range;

use bytes::Bytes;

use crate::{
    codecs::jpeg_header,
    core::{
        cursor::wide,
        error::{CodecName, CorruptKind, Error, Result, corrupt, decode_err},
        geom::Size,
        source::{AssociatedDesc, BlobId},
    },
    formats::OpenCtx,
};

use super::image::{listed, whole_jpeg};

/// The first read of the header of an associated JPEG, made four times longer each round until
/// the header ends. No fixed cap: the header is bounded by the image's own bytes, which a read
/// of the image fetches whole, so within `Limits::tile_bytes` already (a fixed 16 MiB cap
/// would fail images that decode).
const FIRST_HEADER_READ: u64 = 64 << 10;

/// The associated image `name`: the whole JPEG at `range` of `blob`, decoded each time it is
/// read. The open reads its header for the size, at most its first `tile_bytes` (past that,
/// its reads fail on the limit before any fetch). One that is damaged, or not in the file, is
/// [`listed`].
pub(crate) async fn jpeg_image(
    cx: &OpenCtx<'_>,
    name: &str,
    blob: BlobId,
    range: Range<u64>,
) -> Result<AssociatedDesc> {
    let size = size_at(cx, blob, &range).await;
    listed(name, size.map(|size| whole_jpeg(name, blob, range, size)))
}

/// The size of the JPEG at `range`, from its header.
async fn size_at(cx: &OpenCtx<'_>, blob: BlobId, range: &Range<u64>) -> Result<Size> {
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
    let limit = cx.limits().tile_bytes.as_bytes();
    let stop = range.end.min(range.start.saturating_add(limit));
    let mut header = Header::new(range.start..stop);
    loop {
        let more = cx.read(blob, header.next()).await?;
        if let Some(size) = header.push(more)? {
            return Ok(size);
        }
    }
}

/// The header of a JPEG, read from the start of the image in rounds.
pub(super) struct Header {
    image: Range<u64>,
    /// Bytes from the start the next round reads up to.
    want: u64,
    read: Bytes,
}

impl Header {
    /// The header of the JPEG at `image`.
    pub(super) fn new(image: Range<u64>) -> Header {
        Header {
            image,
            want: FIRST_HEADER_READ,
            read: Bytes::new(),
        }
    }

    /// What the next round reads: only the bytes past the last one's, as a long read is not
    /// kept by the store.
    pub(super) fn next(&self) -> Range<u64> {
        let Range { start, end } = self.image;
        start.saturating_add(wide(self.read.len()))..start.saturating_add(self.want).min(end)
    }

    /// Adds the bytes of [`Header::next`]: the size of the image once its header ends, `None`
    /// when another round is needed.
    pub(super) fn push(&mut self, more: Bytes) -> Result<Option<Size>> {
        self.read = joined(&self.read, more);
        match jpeg_size(&self.read)? {
            None if self.next().end == self.image.end => Err(no_scan()),
            size => {
                self.want = self.want.saturating_mul(4);
                Ok(size)
            }
        }
    }
}

/// The size the JPEG that starts with `bytes` declares, `None` when its header does not end in
/// them.
///
/// # Errors
///
/// `bytes` start no JPEG, or its frame has a side of 0 (a height given after the scan, or
/// damaged): both JPEG back-ends refuse it, and it has no pixels.
pub(crate) fn jpeg_size(bytes: &[u8]) -> Result<Option<Size>> {
    match jpeg_header(bytes)? {
        Some(h) if h.width == 0 || h.height == 0 => Err(decode_err(
            CodecName::Jpeg,
            format!("JPEG: a frame of {}x{} pixels", h.width, h.height),
        )),
        h => Ok(h.map(|h| Size {
            w: h.width,
            h: h.height,
        })),
    }
}

/// A JPEG that ends inside its header.
pub(crate) fn no_scan() -> Error {
    corrupt(CorruptKind::Truncated, "JPEG: no scan")
}

/// The bytes of `a` then `b`: `b` itself when `a` is empty (no copy).
fn joined(a: &Bytes, b: Bytes) -> Bytes {
    if a.is_empty() {
        return b;
    }
    Bytes::from([a.as_ref(), b.as_ref()].concat())
}
