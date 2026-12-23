//! An associated image of one chunk, or one that could not be read at open.

use std::{ops::Range, sync::Arc};

use smallvec::{SmallVec, smallvec};

use crate::{
    core::{
        error::{CorruptKind, Error, Result, corrupt},
        geom::{Extent, Grid, Point, Size},
        io::Access,
        plan::{PlanError, Tables},
        source::{
            AssociatedDesc, BlobId, ChunkIndex, Codec, FrameRule, JpegColor, Layout, LevelSource,
            Loc, Missing,
        },
    },
    formats::main_file_fails_the_open,
};

/// The associated image `name`: the JPEG at `range` of `blob`, of `size` pixels.
pub(crate) fn whole_jpeg(
    name: &str,
    blob: BlobId,
    range: Range<u64>,
    size: Size,
) -> AssociatedDesc {
    let index = Arc::new(Whole { blob, range, size });
    one_chunk(name, size, smallvec![jpeg_codec()], index)
}

/// The associated image `name`, that could not be read at open: no pixels, and `why`, of its own
/// kind, at each read.
pub(crate) fn failed(name: &str, why: Error) -> AssociatedDesc {
    let none = Size { w: 0, h: 0 };
    one_chunk(name, none, SmallVec::new(), Arc::new(Failed(Arc::new(why))))
}

/// [`failed`] with `why` as the error of a damaged file.
pub(crate) fn broken(name: &str, why: &Error) -> AssociatedDesc {
    failed(name, corrupt(CorruptKind::Other, why.to_string()))
}

/// The associated image `name` as the open lists it. A damaged one, or one of a kind not read,
/// does not fail the open, as it is decoded only when asked: it is listed with no pixels, and
/// reading it gives its error. A limit or a failed fetch is the open's own failure.
pub(crate) fn listed(name: &str, image: Result<AssociatedDesc>) -> Result<AssociatedDesc> {
    match image {
        Err(e) if !main_file_fails_the_open(&e) => Ok(failed(name, e)),
        image => image,
    }
}

/// An image of one chunk of `size` pixels.
pub(super) fn one_chunk(
    name: &str,
    size: Size,
    codecs: SmallVec<[Codec; 1]>,
    index: Arc<dyn ChunkIndex>,
) -> AssociatedDesc {
    let extent = Extent {
        w: size.w.into(),
        h: size.h.into(),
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
            codecs,
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        },
    }
}

/// The codec of a whole JPEG image: one frame of exactly the size its header gives.
pub(super) fn jpeg_codec() -> Codec {
    Codec::Jpeg {
        tables: None,
        color: JpegColor::Auto,
        invert: false,
        frame: FrameRule::Exact,
        overwritten_absent: false,
    }
}

/// The one chunk of an image.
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
    ) -> Result<(), PlanError> {
        out.extend(
            chunks
                .iter()
                .map(|&c| (c == 0).then(|| whole(self.blob, &self.range, self.size))),
        );
        Ok(())
    }
}

/// Where the one chunk of an image is.
pub(super) fn whole(blob: BlobId, range: &Range<u64>, size: Size) -> Loc {
    Loc {
        blob,
        ranges: smallvec![range.clone()],
        codec: 0,
        size,
    }
}

/// The index of an image that could not be read at open.
struct Failed(Arc<Error>);

impl ChunkIndex for Failed {
    fn locate_many(
        &self,
        _: &[u64],
        _: &Tables<'_>,
        _: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        Err(PlanError::Fail(Error::Shared(Arc::clone(&self.0))))
    }
}
