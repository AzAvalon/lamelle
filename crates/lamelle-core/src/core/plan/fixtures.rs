//! A small slide, and a blob, an index and decoders that must not be used, for the tests of the plan.

use super::tables::{PlanError, Tables};
use crate::core::{
    error::{Error, Limit, Result},
    geom::{Extent, Grid, Point, Size},
    io::{Access, Blob, BoxFut, Version},
    pixel::SampleLayout,
    source::{
        BlobId, ChunkIndex, Codec, ImageDesc, Layout, LevelSource, Loc, Metadata, Missing, Plane,
        SlideDesc, SlideIdentity,
    },
};
use bytes::Bytes;
use smallvec::smallvec;
use std::{collections::BTreeMap, ops::Range, sync::Arc};

/// A blob whose every read panics: `plan` must not touch it (invariant I2).
pub(super) struct Boom;

impl Blob for Boom {
    fn len(&self) -> u64 {
        64
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        panic!("try_get");
    }

    fn get<'a>(&'a self, _: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        panic!("get");
    }
}

pub(super) struct NoReduce;

impl crate::core::source::Decoders for NoReduce {
    fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<crate::core::source::FrameInfo> {
        panic!("probe");
    }
    fn decode(
        &self,
        _: &Codec,
        _: &[Bytes],
        _: &crate::core::source::DecodeReq,
        _: &crate::core::source::DecodeCx<'_>,
    ) -> Result<crate::core::chunk::Chunk> {
        panic!("decode");
    }
    fn can_reduce(&self, _: &Codec, shift: u8) -> bool {
        (1..=3).contains(&shift)
    }
    fn heavy_pixels(&self, _: &Codec) -> u64 {
        u64::MAX
    }
    fn name(&self, _: &Codec) -> crate::core::error::CodecName {
        crate::core::error::CodecName::Raw
    }
}

pub(super) struct FixedIndex;

impl ChunkIndex for FixedIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        for &chunk in chunks {
            out.push(Some(Loc {
                blob: BlobId(0),
                ranges: smallvec![0..1],
                codec: 0,
                size: Size { w: 1, h: 1 },
            }));
            let _ = chunk;
        }
        Ok(())
    }
}

pub(super) fn slide() -> SlideDesc {
    let grid = Grid {
        extent: Extent { w: 256, h: 256 },
        tile: Size { w: 64, h: 64 },
        origin: Point::default(),
        clipped_edge: true,
    };
    SlideDesc {
        identity: SlideIdentity {
            driver: "test",
            location: "mem".into(),
            versions: vec![None],
            limits: None,
        },
        meta: Metadata {
            container: crate::core::source::Container::Tiff,
            vendor: None,
            flavor: "test",
            mpp: None,
            objective_power: None,
            bounds: None,
            background: [0, 0, 0],
        },
        properties: BTreeMap::new(),
        images: vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: [9, 8, 7],
            levels: vec![LevelSource {
                extent: grid.extent,
                downsample: 1.0,
                tile_hint: grid.tile,
                layout: Layout::Grid {
                    grid,
                    index: Arc::new(FixedIndex),
                },
                codecs: smallvec![Codec::Raw(crate::core::source::RawLayout::Bgr {
                    wide: false
                })],
                missing: Missing::Background,
                access: Access::Tiles,
                regions: None,
            }],
        }],
        associated: Vec::new(),
        icc: None,
        blobs: vec![Arc::new(Boom)],
        profile: crate::core::io::ProfileId(0),
    }
}

pub(super) fn limit_of(err: &Error) -> Option<Limit> {
    match err {
        Error::LimitExceeded { limit, .. } => Some(*limit),
        _ => None,
    }
}
