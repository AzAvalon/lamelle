//! Decoded chunks and the keys they are cached under.

use super::{
    buf::{PoolBuf, Pooled},
    error::{CorruptKind, Result, corrupt},
    geom::{Rect, Size},
    pixel::{SampleLayout, SampleType},
};

/// What the cache counts for an entry beyond its buffers.
const OVERHEAD: usize = 64;

/// A decoded chunk. The chunk cache stores `Arc<Chunk>`.
pub enum Chunk {
    /// 8-bit samples, rows packed, interleaved.
    U8 {
        size: Size,
        layout: SampleLayout,
        data: PoolBuf<u8>,
    },
    /// 16-bit samples, rows packed, interleaved.
    U16 {
        size: Size,
        layout: SampleLayout,
        data: PoolBuf<u16>,
    },
    /// iSyntax wavelet coefficients.
    Coeffs(Box<[i16]>),
    /// Stored as missing: paints nothing.
    Absent,
}

impl Chunk {
    /// The weight in the cache: the bytes of its buffers, and a header.
    pub fn bytes(&self) -> usize {
        let data = match self {
            Chunk::U8 { data, .. } => data.capacity(),
            Chunk::U16 { data, .. } => data.capacity().saturating_mul(2),
            Chunk::Coeffs(c) => c.len().saturating_mul(2),
            Chunk::Absent => 0,
        };
        data.saturating_add(OVERHEAD)
    }

    /// The size in pixels of a chunk of pixels.
    pub fn size(&self) -> Option<Size> {
        match self {
            Chunk::U8 { size, .. } | Chunk::U16 { size, .. } => Some(*size),
            Chunk::Coeffs(_) | Chunk::Absent => None,
        }
    }

    /// The sample layout of a chunk of pixels.
    pub fn layout(&self) -> Option<SampleLayout> {
        match self {
            Chunk::U8 { layout, .. } | Chunk::U16 { layout, .. } => Some(*layout),
            Chunk::Coeffs(_) | Chunk::Absent => None,
        }
    }

    /// The chunk, if its samples fill exactly its size in its layout, of the sample type of its
    /// variant. What a decoder returns is checked once before it is cached or painted, so a
    /// decoder trusting a size read from the file fails the read instead of panicking in the
    /// paint (an out-of-bounds slice).
    pub fn checked(self) -> Result<Chunk> {
        match &self {
            Chunk::U8 { size, layout, data } => filled(*size, *layout, SampleType::U8, data)?,
            Chunk::U16 { size, layout, data } => filled(*size, *layout, SampleType::U16, data)?,
            Chunk::Coeffs(_) | Chunk::Absent => {}
        }
        Ok(self)
    }
}

/// `Ok` when `data` holds exactly the samples of `size` pixels of `layout`, of type `sample`.
fn filled<T: Pooled>(
    size: Size,
    layout: SampleLayout,
    sample: SampleType,
    data: &PoolBuf<T>,
) -> Result<()> {
    if layout.sample != sample {
        return Err(corrupt(
            CorruptKind::Inconsistent,
            format!(
                "a decoded chunk of {:?} samples holds {sample:?} samples",
                layout.sample
            ),
        ));
    }
    // u32 x u32 fits in u64, times the channels may not (a wrapped size would pass a short
    // buffer)
    let want = size.pixels().checked_mul(u64::from(layout.channels));
    if want != u64::try_from(data.len()).ok() {
        return Err(corrupt(
            CorruptKind::Inconsistent,
            format!(
                "a decoded {}x{} chunk has {} samples of pixels, not {}",
                size.w,
                size.h,
                data.len(),
                want.map_or("a size past u64".into(), |n| n.to_string())
            ),
        ));
    }
    Ok(())
}

/// A small id for one slide content, handed out by the engine's registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlideId(pub u32);

/// The cache key of a chunk. Drivers never build one: the core does, from the image, the
/// level, the kind and the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChunkKey {
    pub slide: SlideId,
    pub image: u16,
    pub level: u16,
    pub kind: ChunkKind,
    pub index: u64,
}

/// What a cached chunk is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChunkKind {
    /// A stored chunk; `reduce` 0 is native, 1 to 3 decoded at 1/2, 1/4, 1/8.
    Pixels { reduce: u8 },
    /// iSyntax: a decoded codeblock.
    Coeffs { band: u8 },
    /// A computed chunk on a grid; the index is the chunk index.
    Derived { variant: u32 },
    /// A computed rectangle; the index is the rectangle, packed by [`pack_region`].
    Region { variant: u32 },
}

/// Bits of the packed x, y, width and height of a region.
const REGION_BITS: [u32; 4] = [20, 20, 12, 12];

/// `r`, in pixels of its level, packed into a chunk index: x in 20 bits, y in 20 bits, width in
/// 12 bits, height in 12 bits. `None` for a rectangle that does not fit, which is then not
/// cached.
pub fn pack_region(r: Rect) -> Option<u64> {
    let fits = |v: u64, bits: u32| v < 1 << bits;
    let (x, y) = (u64::try_from(r.x).ok()?, u64::try_from(r.y).ok()?);
    let (w, h) = (u64::from(r.w), u64::from(r.h));
    let [bx, by, bw, bh] = REGION_BITS;
    (fits(x, bx) && fits(y, by) && fits(w, bw) && fits(h, bh))
        .then_some(x << (by + bw + bh) | y << (bw + bh) | w << bh | h)
}

/// The rectangle [`pack_region`] packed into `index`.
pub fn unpack_region(index: u64) -> Rect {
    let [_, by, bw, bh] = REGION_BITS;
    let field = |shift: u32, bits: u32| (index >> shift) & ((1 << bits) - 1);
    // each field is at most 20 bits: the conversions cannot fail
    Rect {
        x: i64::try_from(index >> (by + bw + bh)).unwrap_or(0),
        y: i64::try_from(field(bw + bh, by)).unwrap_or(0),
        w: u32::try_from(field(bh, bw)).unwrap_or(0),
        h: u32::try_from(field(0, bh)).unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{buf::BufPool, error::Error, pixel::Color};

    #[test]
    fn keys_are_small_and_copy() {
        fn copy<T: Copy>() {}
        copy::<ChunkKey>();
        assert!(size_of::<ChunkKey>() <= 32, "{}", size_of::<ChunkKey>());
    }

    fn rgb(pool: &BufPool, w: u32, h: u32, len: usize) -> Chunk {
        Chunk::U8 {
            size: Size { w, h },
            layout: SampleLayout::RGB8,
            data: pool.pixels_from(&vec![5u8; len]),
        }
    }

    #[rstest::rstest]
    #[case::exact(4, 3, 36, true)]
    #[case::short(4, 3, 35, false)]
    #[case::long(4, 3, 37, false)]
    #[case::empty(0, 7, 0, true)]
    #[case::huge(u32::MAX, u32::MAX, 3, false)]
    fn rgb_chunks_are_checked_against_their_size(
        #[case] w: u32,
        #[case] h: u32,
        #[case] len: usize,
        #[case] ok: bool,
    ) {
        let pool = BufPool::new(0);
        match rgb(&pool, w, h, len).checked() {
            Ok(c) => {
                assert!(ok);
                assert_eq!(c.size(), Some(Size { w, h }));
                assert_eq!(c.layout(), Some(SampleLayout::RGB8));
            }
            Err(Error::Corrupt(c)) => {
                assert!(!ok);
                assert_eq!(c.what, CorruptKind::Inconsistent);
                assert!(
                    c.detail
                        .starts_with(&format!("a decoded {w}x{h} chunk has {len} samples"))
                );
            }
            Err(e) => panic!("{e:?}"),
        }
    }

    #[test]
    fn sixteen_bit_chunks_count_samples_and_match_their_type() {
        let pool = BufPool::new(0);
        let gray = Chunk::U16 {
            size: Size { w: 3, h: 2 },
            layout: SampleLayout::GRAY16,
            data: pool.pixels_from(&[1u16; 6]),
        };
        assert!(gray.checked().is_ok());
        let wrong_type = Chunk::U16 {
            size: Size { w: 3, h: 2 },
            layout: SampleLayout::GRAY8,
            data: pool.pixels_from(&[1u16; 6]),
        };
        assert!(wrong_type.checked().is_err());
        let wrong_type = Chunk::U8 {
            size: Size { w: 3, h: 2 },
            layout: SampleLayout {
                channels: 1,
                sample: SampleType::U16,
                color: Color::Gray,
            },
            data: pool.pixels_from(&[1u8; 6]),
        };
        assert!(wrong_type.checked().is_err());
        assert!(Chunk::Absent.checked().is_ok());
        assert!(Chunk::Coeffs(vec![1, 2].into()).checked().is_ok());
    }

    /// The weight is the buffers' bytes (capacity, what is held) plus 64.
    #[test]
    fn weights_are_buffer_bytes_plus_64() {
        let pool = BufPool::new(0);
        let mut data = pool.empty::<u8>(100);
        data.extend_from_slice(&[0; 30]);
        let c = Chunk::U8 {
            size: Size { w: 10, h: 1 },
            layout: SampleLayout::RGB8,
            data,
        };
        assert_eq!(c.bytes(), 164);
        let c = Chunk::U16 {
            size: Size { w: 10, h: 1 },
            layout: SampleLayout::GRAY16,
            data: pool.empty::<u16>(10),
        };
        assert_eq!(c.bytes(), 84);
        assert_eq!(Chunk::Coeffs(vec![0; 50].into()).bytes(), 164);
        assert_eq!(Chunk::Absent.bytes(), 64);
        assert_eq!(Chunk::Absent.size(), None);
    }

    #[rstest::rstest]
    #[case::origin(Rect::new(0, 0, 0, 0))]
    #[case::largest(Rect::new((1 << 20) - 1, (1 << 20) - 1, 4095, 4095))]
    #[case::typical(Rect::new(12_345, 678, 512, 384))]
    fn regions_that_fit_pack_and_unpack(#[case] r: Rect) {
        let i = pack_region(r).unwrap();
        assert_eq!(unpack_region(i), r);
    }

    /// The packing of the iSyntax region keys, bit for bit.
    #[test]
    fn packing_matches_the_region_key_layout() {
        let r = Rect::new(0x8_1234, 0x5_6789, 0xabc, 0xdef);
        assert_eq!(
            pack_region(r),
            Some(0x8_1234 << 44 | 0x5_6789 << 24 | 0xabc << 12 | 0xdef)
        );
    }

    #[rstest::rstest]
    #[case::x(Rect::new(1 << 20, 0, 1, 1))]
    #[case::y(Rect::new(0, 1 << 20, 1, 1))]
    #[case::w(Rect::new(0, 0, 4096, 1))]
    #[case::h(Rect::new(0, 0, 1, 4096))]
    #[case::negative_x(Rect::new(-1, 0, 1, 1))]
    #[case::negative_y(Rect::new(0, i64::MIN, 1, 1))]
    #[case::huge(Rect::new(i64::MAX, i64::MAX, u32::MAX, u32::MAX))]
    fn regions_that_do_not_fit_are_not_packed(#[case] r: Rect) {
        assert_eq!(pack_region(r), None);
    }
}
