//! What each codec can do and what its chunks cost, in one table: [`Codec::ability`].

use super::{
    error::CodecName,
    geom::Size,
    limits::Limits,
    source::{ByteStep, Codec, FrameRule, Packed, RawLayout, RegionWorth},
};

/// What a codec can do with a chunk, and what the chunk costs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ability {
    /// The codec, for errors and statistics.
    pub name: CodecName,
    /// The most a chunk is reduced by the decode itself, as a power of two: 3 is 1/8.
    pub reduce: u8,
    /// The chunks of which a part is worth decoding alone; `None`: chunks are decoded whole.
    pub regions: Option<RegionWorth>,
    /// Pixels from which one chunk is worth a pool hand-off.
    pub heavy_pixels: u64,
    /// The frame size a stream may declare: it bounds the pixels a chunk decodes.
    pub frame: FrameRule,
    /// The scale its chunks always decode at, as a power of two, before any reduction.
    pub shift: u8,
    /// What a read counts as held for a pixel of a decoded chunk, in 8-bit RGB pixels (3 bytes).
    /// JPEG XR of 16-bit samples counts 1, the pixel it returns, but holds three times that until
    /// the decode ends: the samples as decoded (6 bytes) are narrowed into another buffer.
    pub held_per_pixel: u64,
}

impl Ability {
    /// Decode cost threshold for parallel decodes, in pixels a chunk.
    pub const HEAVY_PIXELS: u64 = 256 * 1024;

    /// [`Self::HEAVY_PIXELS`] of JPEG 2000 chunks, several times slower to decode per pixel than
    /// JPEG: a 256 x 256 one takes 0.7 to 1.6 ms.
    const HEAVY_J2K: u64 = 64 * 1024;

    /// [`Self::HEAVY_PIXELS`] of TIFF samples coded with LZW or deflate: about 11 ns a pixel (a
    /// 750 x 32 deflate strip, 24,000 pixels, takes 0.27 ms), several times JPEG's. A strip of a
    /// strip TIFF is then worth a pool hand-off, as one job a strip.
    const HEAVY_SLOW: u64 = 16 * 1024;

    /// [`Self::HEAVY_PIXELS`] of Hamamatsu NGR (VMU) chunks: 16-bit samples narrowed to 8, a
    /// column 64 rows high (200 x 64, about 8 us). A window of a VMU level is tens of them; one
    /// job each runs 1.4 to 1.8 times faster than one thread.
    const HEAVY_NGR: u64 = 8 * 1024;

    /// A codec that decodes its chunks whole, at full resolution, to RGB of 8 bits, from a
    /// stream of exactly their size.
    pub const fn whole(name: CodecName) -> Ability {
        Ability {
            name,
            reduce: 0,
            regions: None,
            heavy_pixels: Self::HEAVY_PIXELS,
            frame: FrameRule::Exact,
            shift: 0,
            held_per_pixel: 1,
        }
    }

    /// The most pixels the stream of a chunk of `size` may declare without being refused.
    pub fn frame_pixels(&self, size: Size, limits: &Limits) -> u64 {
        match self.frame {
            // a single strip may be declared 2^32 rows high; the decoder stops at its limit
            FrameRule::Within(nominal) => nominal
                .pixels()
                .min(limits.decode_pixels)
                .max(size.pixels()),
            FrameRule::Exact | FrameRule::AtMost => size.pixels(),
        }
    }

    /// The most a chunk whose stream declares `frame` pixels holds once decoded at 1/2^`reduce`,
    /// in 8-bit RGB pixels.
    pub fn held_pixels(&self, frame: u64, reduce: u8) -> u64 {
        let halvings = u32::from(self.shift.min(8)) + u32::from(reduce.min(8));
        (frame >> (2 * halvings)).saturating_mul(self.held_per_pixel)
    }
}

/// The codec of TIFF samples of `compression` ([`SampleSpec`](super::source::SampleSpec)).
pub(crate) const fn compression_name(compression: u16) -> CodecName {
    match compression {
        5 => CodecName::Lzw,
        8 | 32946 => CodecName::Deflate,
        32773 => CodecName::PackBits,
        50000 => CodecName::Zstd,
        _ => CodecName::Raw,
    }
}

impl Packed {
    /// The inner codec's, its chunks as costly as the bytes before it make them.
    fn ability(&self) -> Ability {
        let inner = self.inner.ability();
        let named = |step| match step {
            ByteStep::Zstd => Some(CodecName::Zstd),
            ByteStep::Gzip => Some(CodecName::Deflate),
            ByteStep::Crc32c => None,
        };
        let packing = self.steps.iter().copied().find_map(named);
        let name = match inner.name {
            CodecName::Raw => packing.unwrap_or(CodecName::Raw),
            name => name,
        };
        let slow = matches!(name, CodecName::Png | CodecName::Deflate);
        Ability {
            name,
            heavy_pixels: if slow {
                Ability::HEAVY_SLOW
            } else {
                inner.heavy_pixels
            },
            ..inner
        }
    }
}

impl Codec {
    /// What this codec can do. [`Codec::Custom`] asks the format's decoder.
    pub fn ability(&self) -> Ability {
        match self {
            Codec::Jpeg {
                frame,
                overwritten_absent,
                ..
            } => Ability {
                reduce: 3,
                // the scan above the part is read whatever its width: a part costs a third to two
                // thirds of the tile. A tile that may be rebuilt from the finer level is looked
                // at whole
                regions: (!overwritten_absent).then_some(RegionWorth {
                    after: 4,
                    ..RegionWorth::LARGE
                }),
                frame: *frame,
                ..Ability::whole(CodecName::Jpeg)
            },
            Codec::JpegDeep { frame, .. } => Ability {
                frame: *frame,
                ..Ability::whole(CodecName::Jpeg)
            },
            // blocks of about 256 x 256 pixels: the decode of a part skips the inverse transform
            // of the blocks outside it, which pays from half a block. No reduced read is planned
            // for them (NDPI, VMS)
            Codec::RestartJpeg(jpeg) => Ability {
                regions: Some(RegionWorth {
                    min_pixels: 1 << 15,
                    share: 2,
                    after: 0,
                }),
                shift: jpeg.shift,
                ..Ability::whole(CodecName::Jpeg)
            },
            Codec::J2k { frame, .. } => Ability {
                reduce: 3,
                regions: Some(RegionWorth::LARGE),
                heavy_pixels: Ability::HEAVY_J2K,
                frame: *frame,
                ..Ability::whole(CodecName::J2k)
            },
            Codec::JpegXr { .. } => Ability {
                regions: Some(RegionWorth::LARGE),
                ..Ability::whole(CodecName::JpegXr)
            },
            Codec::Samples(spec) => match compression_name(spec.compression) {
                name @ (CodecName::Lzw | CodecName::Deflate) => Ability {
                    heavy_pixels: Ability::HEAVY_SLOW,
                    ..Ability::whole(name)
                },
                name => Ability::whole(name),
            },
            Codec::DicomRle(_) => Ability::whole(CodecName::Rle),
            Codec::Zstd { .. } => Ability::whole(CodecName::Zstd),
            // decoded at memory speed: never worth a hand-off (MIRAX, the only images of these
            // codecs)
            Codec::Png => Ability {
                heavy_pixels: u64::MAX,
                ..Ability::whole(CodecName::Png)
            },
            Codec::Bmp => Ability {
                heavy_pixels: u64::MAX,
                ..Ability::whole(CodecName::Bmp)
            },
            Codec::Raw(RawLayout::Ngr) => Ability {
                heavy_pixels: Ability::HEAVY_NGR,
                ..Ability::whole(CodecName::Raw)
            },
            Codec::Raw(_) => Ability::whole(CodecName::Raw),
            // VSI levels hold JPEG 2000 tiles; a decode error names what the bytes held
            Codec::Sniff { .. } => Ability::whole(CodecName::J2k),
            Codec::Custom(decoder) => decoder.ability(),
            // three planes interleaved: whole, at full resolution
            Codec::Planes(inner) => Ability {
                reduce: 0,
                regions: None,
                ..inner.ability()
            },
            Codec::Items(inner) => inner.ability(),
            Codec::Webp => Ability {
                heavy_pixels: Ability::HEAVY_SLOW,
                ..Ability::whole(CodecName::Webp)
            },
            Codec::Packed(packed) => packed.ability(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;

    use super::*;
    use crate::core::{
        chunk::Chunk,
        error::Result,
        pixel::SampleLayout,
        source::{
            ChunkDecoder, DecodeCx, DecodeReq, FrameInfo, J2kColor, JpegColor, RestartJpeg,
            SampleSpec, Samples, Ycbcr,
        },
    };

    const NOMINAL: Size = Size { w: 1000, h: 500 };
    const FRAME: FrameRule = FrameRule::Within(NOMINAL);

    fn jpeg(overwritten_absent: bool) -> Codec {
        Codec::Jpeg {
            tables: None,
            color: JpegColor::Auto,
            invert: false,
            frame: FRAME,
            overwritten_absent,
        }
    }

    fn j2k(frame: FrameRule) -> Codec {
        Codec::J2k {
            color: J2kColor::Rgb,
            frame,
        }
    }

    fn samples(compression: u16) -> Codec {
        Codec::Samples(Arc::new(SampleSpec {
            compression,
            samples: Samples {
                per_pixel: 3,
                bits: 8,
                predictor: 1,
                photometric: 2,
                ycbcr: Ycbcr::DEFAULT,
                big_endian: false,
            },
        }))
    }

    fn restart(shift: u8) -> Codec {
        Codec::RestartJpeg(Arc::new(RestartJpeg {
            header: Bytes::new(),
            sof: 0,
            segment: NOMINAL,
            ends_marked: false,
            shift,
        }))
    }

    /// A format's decoder of coefficients.
    struct Own;

    impl ChunkDecoder for Own {
        fn probe(&self, _: &[Bytes]) -> Result<FrameInfo> {
            unreachable!("not probed")
        }
        fn decode(&self, _: &[Bytes], _: &DecodeReq, _: &DecodeCx<'_>) -> Result<Chunk> {
            unreachable!("not decoded")
        }
        fn ability(&self) -> Ability {
            Ability {
                heavy_pixels: 1,
                held_per_pixel: 6,
                ..Ability::whole(CodecName::Hulsken)
            }
        }
    }

    /// Of every codec: its name, the reductions it decodes, whether it decodes parts, and the
    /// pixels from which its chunks go to the pool.
    #[rstest::rstest]
    #[case::jpeg(jpeg(false), CodecName::Jpeg, 3, true, 1 << 18)]
    #[case::jpeg_overwritten(jpeg(true), CodecName::Jpeg, 3, false, 1 << 18)]
    #[case::restart(restart(1), CodecName::Jpeg, 0, true, 1 << 18)]
    #[case::j2k(j2k(FRAME), CodecName::J2k, 3, true, 1 << 16)]
    #[case::jpeg_xr(Codec::JpegXr { wide: false }, CodecName::JpegXr, 0, true, 1 << 18)]
    #[case::uncompressed(samples(1), CodecName::Raw, 0, false, 1 << 18)]
    #[case::lzw(samples(5), CodecName::Lzw, 0, false, 1 << 14)]
    #[case::deflate(samples(8), CodecName::Deflate, 0, false, 1 << 14)]
    #[case::old_deflate(samples(32946), CodecName::Deflate, 0, false, 1 << 14)]
    #[case::packbits(samples(32773), CodecName::PackBits, 0, false, 1 << 18)]
    #[case::zstd(samples(50000), CodecName::Zstd, 0, false, 1 << 18)]
    #[case::rle(Codec::DicomRle(SampleLayout::RGB8), CodecName::Rle, 0, false, 1 << 18)]
    #[case::png(Codec::Png, CodecName::Png, 0, false, u64::MAX)]
    #[case::bmp(Codec::Bmp, CodecName::Bmp, 0, false, u64::MAX)]
    #[case::bgr(Codec::Raw(RawLayout::Bgr { wide: false }), CodecName::Raw, 0, false, 1 << 18)]
    #[case::ngr(Codec::Raw(RawLayout::Ngr), CodecName::Raw, 0, false, 1 << 13)]
    #[case::sniff(Codec::Sniff { raw: true }, CodecName::J2k, 0, false, 1 << 18)]
    #[case::own(Codec::Custom(Arc::new(Own)), CodecName::Hulsken, 0, false, 1)]
    #[case::jpeg_planes(Codec::Planes(Arc::new(jpeg(false))), CodecName::Jpeg, 0, false, 1 << 18)]
    #[case::lzw_planes(Codec::Planes(Arc::new(samples(5))), CodecName::Lzw, 0, false, 1 << 14)]
    #[case::j2k_planes(Codec::Planes(Arc::new(j2k(FRAME))), CodecName::J2k, 0, false, 1 << 16)]
    #[case::items(Codec::Items(Arc::new(j2k(FRAME))), CodecName::J2k, 3, true, 1 << 16)]
    fn abilities(
        #[case] codec: Codec,
        #[case] name: CodecName,
        #[case] reduce: u8,
        #[case] regions: bool,
        #[case] heavy_pixels: u64,
    ) {
        let a = codec.ability();
        assert_eq!(
            (a.name, a.reduce, a.regions.is_some(), a.heavy_pixels),
            (name, reduce, regions, heavy_pixels)
        );
    }

    /// What a chunk of 1000 x 10 pixels may decode and hold: the nominal tile of a strip, the
    /// decode limit of a strip of endless rows, the chunk's own size when the stream is held to
    /// it, a level's own scale, coefficients of several channels.
    #[rstest::rstest]
    #[case::nominal(jpeg(false), 500_000, 500_000)]
    #[case::endless(j2k(FrameRule::Within(Size { w: 1000, h: u32::MAX })), 1 << 27, 1 << 27)]
    #[case::shorter_nominal(j2k(FrameRule::Within(Size { w: 10, h: 10 })), 10_000, 10_000)]
    #[case::exact(j2k(FrameRule::Exact), 10_000, 10_000)]
    #[case::at_most(j2k(FrameRule::AtMost), 10_000, 10_000)]
    #[case::planes(Codec::Planes(Arc::new(jpeg(false))), 500_000, 500_000)]
    #[case::items(Codec::Items(Arc::new(jpeg(false))), 500_000, 500_000)]
    #[case::own_scale(restart(1), 10_000, 2500)]
    #[case::coefficients(Codec::Custom(Arc::new(Own)), 10_000, 60_000)]
    fn chunks_cost_what_their_stream_may_declare(
        #[case] codec: Codec,
        #[case] frame: u64,
        #[case] held: u64,
    ) {
        let a = codec.ability();
        let size = Size { w: 1000, h: 10 };
        assert_eq!(a.frame_pixels(size, &Limits::DEFAULT), frame);
        assert_eq!(a.held_pixels(frame, 0), held);
        assert_eq!(a.held_pixels(frame, 2), held / 16);
    }
}
