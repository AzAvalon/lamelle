//! The chunks of a CZI level: each subblock placed at its own position, painted in the order of
//! its mosaic index; one fetch per subblock, its segment from the start (the data offset is in
//! its header), and a decoder that finds the data in those bytes.

use std::sync::Arc;

use bytes::Bytes;
use smallvec::SmallVec;

use crate::{
    codecs::CodecSet,
    core::{
        chunk::Chunk,
        error::{CodecName, CorruptKind, Result, corrupt},
        geom::{Region, Size},
        plan::{PlanError, Tables},
        source::{
            BlobId, ChunkDecoder, ChunkIndex, Codec, DataRegions, DecodeCx, DecodeReq, Decoders,
            FrameInfo, Loc, RegionWorth,
        },
    },
};

use super::container::data_in;

/// One chunk of the slide: a subblock's segment from its start.
#[derive(Clone, Copy, Debug)]
pub(super) struct Segment {
    /// Absolute file position of the segment.
    pub(super) pos: u64,
    /// Bytes of it a read fetches: its header, metadata and data, at most what they can take.
    pub(super) extent: u64,
    /// The level's codec of the subblock.
    pub(super) codec: u16,
    /// Its stored size.
    pub(super) size: Size,
}

/// Where a level's subblocks are: chunk `i` is `segments[i]`, subblock `i` of the directory
/// (several levels share the list).
pub(super) struct CziIndex {
    pub(super) blob: BlobId,
    pub(super) segments: Arc<[Option<Segment>]>,
}

impl ChunkIndex for CziIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        for &c in chunks {
            let found = usize::try_from(c)
                .ok()
                .and_then(|i| *self.segments.get(i)?)
                .map(|s| {
                    let mut ranges = SmallVec::new();
                    ranges.push(s.pos..s.pos.saturating_add(s.extent));
                    Loc {
                        blob: self.blob,
                        ranges,
                        codec: s.codec,
                        size: s.size,
                    }
                });
            out.push(found);
        }
        Ok(())
    }
}

/// The data of a subblock in its segment's bytes, decoded by `inner`.
pub(super) struct CziDecoder {
    /// Where the metadata starts in the segment: the subblock's `header_len`.
    pub(super) header_len: u64,
    pub(super) inner: Codec,
    /// Decodes `inner`: JPEG XR, Zstandard and uncompressed samples, whose decoders do not
    /// depend on the engine's back-end choice.
    pub(super) set: Arc<CodecSet>,
}

impl CziDecoder {
    /// The subblock's data in `parts`, the segment's bytes from its start.
    fn data(&self, parts: &[Bytes]) -> Result<Bytes> {
        let [seg] = parts else {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                format!("CZI: a subblock in {} parts", parts.len()),
            ));
        };
        match data_in(self.header_len, seg)? {
            Some(r) => Ok(seg.slice(r)),
            None => Err(corrupt(
                CorruptKind::OutOfRange,
                format!(
                    "CZI: subblock data past the {} bytes read of its segment",
                    seg.len()
                ),
            )),
        }
    }
}

impl ChunkDecoder for CziDecoder {
    fn probe(&self, parts: &[Bytes]) -> Result<FrameInfo> {
        let data = self.data(parts)?;
        self.set.probe(&self.inner, std::slice::from_ref(&data))
    }

    fn decode(&self, parts: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk> {
        let data = self.data(parts)?;
        self.set
            .decode(&self.inner, std::slice::from_ref(&data), req, cx)
    }

    /// The codec of the subblock's data, as errors name it.
    fn name(&self) -> CodecName {
        self.set.name(&self.inner)
    }

    /// As the codec of the subblock's data: JPEG XR decodes regions.
    fn decodes_regions(&self) -> bool {
        self.set.decodes_regions(&self.inner)
    }

    /// As the codec of the subblock's data.
    fn region_worth(&self) -> RegionWorth {
        self.set.region_worth(&self.inner)
    }
}

/// The data regions of a level: the box of each scene's subblocks.
pub(super) struct CziRegions(pub(super) Vec<Region>);

impl DataRegions for CziRegions {
    fn regions(&self, _: &Tables<'_>) -> Result<Vec<Region>, PlanError> {
        Ok(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::CziDecoder;
    use crate::{
        codecs::CodecSet,
        core::{
            error::CodecName,
            source::{Codec, Decoders, RawLayout},
        },
    };

    /// A subblock's codec is named by its data's codec, in
    /// errors, not as the iSyntax decoder.
    #[test]
    fn a_subblock_codec_names_its_data_codec() {
        let set = Arc::new(CodecSet::new());
        let layout = RawLayout::Bgr { wide: false };
        for (inner, want) in [
            (Codec::JpegXr { wide: false }, CodecName::JpegXr),
            (
                Codec::Zstd {
                    czi_header: true,
                    layout,
                },
                CodecName::Zstd,
            ),
            (Codec::Raw(layout), CodecName::Raw),
        ] {
            let codec = Codec::Custom(Arc::new(CziDecoder {
                header_len: 32,
                inner,
                set: Arc::clone(&set),
            }));
            assert_eq!(set.name(&codec), want);
        }
    }
}
