//! Pixel layouts: how a decoded chunk stores its samples, the formats a caller reads, and the
//! conversion between the two.

/// The type of one sample.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleType {
    /// 8 bits, unsigned.
    U8,
    /// 16 bits, unsigned.
    U16,
}

impl SampleType {
    /// Bytes of one sample.
    pub fn bytes(self) -> usize {
        match self {
            SampleType::U8 => 1,
            SampleType::U16 => 2,
        }
    }
}

/// What the channels of a pixel mean.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Color {
    /// One channel of brightness.
    Gray,
    /// Red, green, blue.
    Rgb,
    /// Red, green, blue, alpha.
    Rgba,
}

/// The samples of a decoded chunk: interleaved, rows packed.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SampleLayout {
    /// Samples per pixel.
    pub channels: u8,
    /// The type of each sample.
    pub sample: SampleType,
    /// What the samples mean.
    pub color: Color,
}

impl SampleLayout {
    /// `channels` interleaved samples of type `sample` a pixel, meaning `color`.
    #[must_use]
    pub const fn new(channels: u8, sample: SampleType, color: Color) -> SampleLayout {
        SampleLayout {
            channels,
            sample,
            color,
        }
    }

    /// Three bytes a pixel, red, green, blue: what every reader decodes today.
    pub const RGB8: Self = SampleLayout {
        channels: 3,
        sample: SampleType::U8,
        color: Color::Rgb,
    };
    /// One byte a pixel.
    pub const GRAY8: Self = SampleLayout {
        channels: 1,
        sample: SampleType::U8,
        color: Color::Gray,
    };
    /// Two bytes a pixel, in the machine's byte order.
    pub const GRAY16: Self = SampleLayout {
        channels: 1,
        sample: SampleType::U16,
        color: Color::Gray,
    };
    /// Four bytes a pixel, alpha last, not premultiplied: composed Deep Zoom blocks of an RGBA
    /// pyramid. No driver decodes it.
    pub const RGBA8: Self = SampleLayout {
        channels: 4,
        sample: SampleType::U8,
        color: Color::Rgba,
    };

    /// Bytes of one pixel.
    pub fn bytes_per_pixel(self) -> usize {
        usize::from(self.channels) * self.sample.bytes()
    }
}

/// Pixel layout of the pixels a read returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PixelFormat {
    /// 3 bytes per pixel; areas without data hold the slide background colour.
    Rgb8,
    /// 4 bytes per pixel, not premultiplied; alpha 0 where the slide has no data.
    Rgba8,
    /// 4 bytes per pixel, blue first, not premultiplied; alpha 0 where the slide has no data.
    Bgra8,
    /// 1 byte per pixel.
    Gray8,
    /// 2 bytes per pixel, native byte order.
    Gray16,
    /// 6 bytes per pixel, native byte order.
    Rgb16,
}

impl PixelFormat {
    /// Bytes of one pixel.
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Gray8 => 1,
            PixelFormat::Gray16 => 2,
            PixelFormat::Rgb8 => 3,
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => 4,
            PixelFormat::Rgb16 => 6,
        }
    }

    /// Whether chunks of `layout` paint into this format.
    ///
    /// RGB8 paints into `Rgb8`, `Rgba8` and `Bgra8`. RGBA8 (a composed Deep Zoom block)
    /// paints into `Rgba8` as it is. Grey paints into `Gray8`. 16-bit grey paints into
    /// `Gray16`, and 16-bit RGB into `Rgb16`. The same pairs the canvas converts. Any other
    /// pair is refused before a read fetches.
    pub fn paints_from(self, layout: SampleLayout) -> bool {
        matches!(
            (layout, self),
            (
                SampleLayout::RGB8,
                PixelFormat::Rgb8 | PixelFormat::Rgba8 | PixelFormat::Bgra8
            ) | (SampleLayout::RGBA8, PixelFormat::Rgba8)
                | (SampleLayout::GRAY8, PixelFormat::Gray8)
                | (SampleLayout::GRAY16, PixelFormat::Gray16)
                | (
                    SampleLayout {
                        channels: 3,
                        sample: SampleType::U16,
                        color: Color::Rgb,
                    },
                    PixelFormat::Rgb16,
                )
        )
    }
}

/// Writes the RGB8 pixels of `src` into `dst` in `format`: RGB is copied, RGBA and BGRA are
/// opaque (alpha 255). `dst` holds exactly as many pixels as `src`. `false`, and nothing
/// written, for a format RGB8 does not paint into or slices of different pixel counts.
pub fn rgb8_to(format: PixelFormat, src: &[u8], dst: &mut [u8]) -> bool {
    let (px, rest) = src.as_chunks::<3>();
    let n = px.len();
    if !rest.is_empty() || Some(dst.len()) != n.checked_mul(format.bytes_per_pixel()) {
        return false;
    }
    match format {
        PixelFormat::Rgb8 => dst.copy_from_slice(src),
        PixelFormat::Rgba8 => super::simd::rgb8_to_rgba8::<false>(src, dst),
        PixelFormat::Bgra8 => super::simd::rgb8_to_rgba8::<true>(src, dst),
        _ => return false,
    }
    true
}

/// RGB8 pixels of a `width` x `height` image shrunk by `d` on each side: each pixel the mean of
/// its `d` x `d` box, rounded half up, the edge boxes over the pixels they hold. The image is
/// `ceil(width / d)` x `ceil(height / d)`. `None` when `data` is not `width * height` pixels or
/// `d` is 0.
///
/// A band of `d` rows at a time: its column sums in one pass over the bytes (a loop the compiler
/// vectorises), then each box the sum of `d` of them; a box of a power-of-two count of pixels
/// (every whole box when `d` is a power of two) is divided by a shift.
#[must_use]
pub fn box_downscale_rgb8(
    width: u32,
    height: u32,
    data: &[u8],
    d: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let pixels = u64::from(width).checked_mul(u64::from(height))?;
    if d == 0 || u64::try_from(data.len()).ok()? != pixels.checked_mul(3)? {
        return None;
    }
    let (w, h) = (width.div_ceil(d), height.div_ceil(d));
    // no larger than `data`, whose length was checked
    let n_out = usize::try_from(u64::from(w) * u64::from(h) * 3).ok()?;
    let mut out = vec![0u8; n_out];
    if n_out == 0 {
        return Some((w, h, out));
    }
    let row = usize::try_from(width).ok()? * 3;
    let out_row = usize::try_from(w).ok()? * 3;
    let d = usize::try_from(d).ok()?;
    // a column sum of `d` bytes fits 32 bits up to d = 2^32 / 255
    if d <= (u32::MAX / 255) as usize {
        box_bands::<u32>(data, row, d, &mut out, out_row);
    } else {
        box_bands::<u64>(data, row, d, &mut out, out_row);
    }
    Some((w, h, out))
}

/// [`box_downscale_rgb8`] on rows of `row` bytes (more than 0), the column sums in `A`.
fn box_bands<A: ColumnSum>(data: &[u8], row: usize, d: usize, out: &mut [u8], out_row: usize) {
    let mut sums = vec![A::default(); row];
    for (band, o) in data
        .chunks(row.saturating_mul(d))
        .zip(out.chunks_exact_mut(out_row))
    {
        let mut lines = band.chunks_exact(row);
        // a band holds one row or more
        if let Some(first) = lines.next() {
            for (s, &b) in sums.iter_mut().zip(first) {
                *s = A::from(b);
            }
        }
        for line in lines {
            for (s, &b) in sums.iter_mut().zip(line) {
                *s += A::from(b);
            }
        }
        let rows = (band.len() / row) as u64;
        // the whole boxes of a whole band, then the rest
        let done = if rows == d as u64 {
            A::whole_boxes(&sums, d, o)
        } else {
            0
        };
        for (o, cols) in o.as_chunks_mut::<3>().0[done..]
            .iter_mut()
            .zip(sums[done * d * 3..].chunks(d.saturating_mul(3)))
        {
            let mut acc = [0u64; 3];
            for p in cols.as_chunks::<3>().0 {
                for (a, &s) in acc.iter_mut().zip(p) {
                    *a += s.into();
                }
            }
            // one pixel or more: a band is one row or more, `cols` one pixel or more
            let n = rows * (cols.len() / 3) as u64;
            let shift = n.trailing_zeros();
            *o = acc.map(|sum| {
                let mean = if n.is_power_of_two() {
                    (sum + n / 2) >> shift
                } else {
                    (sum + n / 2) / n
                };
                // a mean of bytes: at most 255
                u8::try_from(mean).unwrap_or(u8::MAX)
            });
        }
    }
}

/// The column sums of a band: 32 bits, or 64 for a band too tall for them.
trait ColumnSum: Copy + Default + From<u8> + std::ops::AddAssign + Into<u64> {
    /// The means of the boxes of a band of `d` rows wholly inside `sums` into `out`, when `d`
    /// is 2, 4 or 8: their count (0 otherwise).
    fn whole_boxes(_sums: &[Self], _d: usize, _out: &mut [u8]) -> usize {
        0
    }
}

impl ColumnSum for u64 {}

impl ColumnSum for u32 {
    fn whole_boxes(sums: &[u32], d: usize, out: &mut [u8]) -> usize {
        match d {
            2 => whole_boxes::<2>(sums, out),
            4 => whole_boxes::<4>(sums, out),
            8 => whole_boxes::<8>(sums, out),
            _ => 0,
        }
    }
}

/// [`ColumnSum::whole_boxes`] for `D` (a power of two up to 8): a box sums `D` column sums of
/// `D` bytes each, at most 64 * 255, and its mean rounded half up is a shift.
fn whole_boxes<const D: usize>(sums: &[u32], out: &mut [u8]) -> usize {
    let shift = 2 * D.trailing_zeros();
    let half = (D * D / 2) as u32;
    let (boxes, _) = sums.as_chunks::<3>().0.as_chunks::<D>();
    for (o, b) in out.as_chunks_mut::<3>().0.iter_mut().zip(boxes) {
        let mut acc = [half; 3];
        for p in b {
            for (a, &s) in acc.iter_mut().zip(p) {
                *a += s;
            }
        }
        // at most (64 * 255 + 32) >> 6 = 255
        *o = acc.map(|a| (a >> shift) as u8);
    }
    boxes.len().min(out.len() / 3)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_rng::Rng;

    #[rstest::rstest]
    #[case::rgb8(SampleLayout::RGB8, 3)]
    #[case::gray8(SampleLayout::GRAY8, 1)]
    #[case::gray16(SampleLayout::GRAY16, 2)]
    #[case::rgb16(SampleLayout { channels: 3, sample: SampleType::U16, color: Color::Rgb }, 6)]
    #[case::rgba8(SampleLayout { channels: 4, sample: SampleType::U8, color: Color::Rgba }, 4)]
    fn layouts_have_their_pixel_size(#[case] l: SampleLayout, #[case] bytes: usize) {
        assert_eq!(l.bytes_per_pixel(), bytes);
    }

    #[rstest::rstest]
    #[case::rgb8(PixelFormat::Rgb8, 3, true)]
    #[case::rgba8(PixelFormat::Rgba8, 4, true)]
    #[case::bgra8(PixelFormat::Bgra8, 4, true)]
    #[case::gray8(PixelFormat::Gray8, 1, false)]
    #[case::gray16(PixelFormat::Gray16, 2, false)]
    #[case::rgb16(PixelFormat::Rgb16, 6, false)]
    fn formats_have_their_pixel_size_and_take_rgb8_or_not(
        #[case] f: PixelFormat,
        #[case] bytes: usize,
        #[case] from_rgb8: bool,
    ) {
        assert_eq!(f.bytes_per_pixel(), bytes);
        assert_eq!(f.paints_from(SampleLayout::RGB8), from_rgb8);
    }

    /// Grey, 16-bit and RGBA layouts paint into the one format of that shape, and into no
    /// other.
    #[rstest::rstest]
    #[case::rgba8(SampleLayout::RGBA8, PixelFormat::Rgba8)]
    #[case::gray8(SampleLayout::GRAY8, PixelFormat::Gray8)]
    #[case::gray16(SampleLayout::GRAY16, PixelFormat::Gray16)]
    #[case::rgb16(
        SampleLayout { channels: 3, sample: SampleType::U16, color: Color::Rgb },
        PixelFormat::Rgb16
    )]
    fn grey_and_wide_layouts_paint_into_their_format(
        #[case] layout: SampleLayout,
        #[case] format: PixelFormat,
    ) {
        for f in [
            PixelFormat::Rgb8,
            PixelFormat::Rgba8,
            PixelFormat::Bgra8,
            PixelFormat::Gray8,
            PixelFormat::Gray16,
            PixelFormat::Rgb16,
        ] {
            assert_eq!(f.paints_from(layout), f == format);
        }
    }

    /// RGB to RGBA is opaque, to BGRA swaps red and blue, to RGB copies.
    #[rstest::rstest]
    #[case::rgb(PixelFormat::Rgb8, &[1, 2, 3, 4, 5, 6])]
    #[case::rgba(PixelFormat::Rgba8, &[1, 2, 3, 255, 4, 5, 6, 255])]
    #[case::bgra(PixelFormat::Bgra8, &[3, 2, 1, 255, 6, 5, 4, 255])]
    fn rgb8_converts(#[case] f: PixelFormat, #[case] want: &[u8]) {
        let mut dst = vec![0xee; want.len()];
        assert!(rgb8_to(f, &[1, 2, 3, 4, 5, 6], &mut dst));
        assert_eq!(dst, want);
        let mut none: [u8; 0] = [];
        assert!(rgb8_to(f, &[], &mut none));
    }

    /// Mismatched lengths or formats RGB8 does not paint into write nothing.
    #[rstest::rstest]
    #[case::short_dst(PixelFormat::Rgba8, 6, 7)]
    #[case::long_dst(PixelFormat::Rgb8, 6, 9)]
    #[case::partial_pixel(PixelFormat::Rgb8, 5, 5)]
    #[case::gray(PixelFormat::Gray8, 6, 2)]
    #[case::rgb16(PixelFormat::Rgb16, 6, 12)]
    fn rgb8_refuses(#[case] f: PixelFormat, #[case] src: usize, #[case] dst: usize) {
        let mut d = vec![0xee; dst];
        assert!(!rgb8_to(f, &vec![1; src], &mut d));
        assert!(d.iter().all(|&b| b == 0xee));
    }

    /// Box means rounded half up, each edge box over the pixels it holds; sizes round up.
    #[rstest::rstest]
    #[case::halves(4, 2, 2, &[[0, 10, 255], [1, 11, 0], [2, 12, 3], [3, 13, 4], [4, 0, 0], [5, 0, 1], [6, 0, 2], [7, 0, 0]], &[[3, 5, 64], [5, 6, 2]])]
    #[case::odd_edge(3, 1, 2, &[[10, 20, 30], [11, 21, 31], [200, 100, 7]], &[[11, 21, 31], [200, 100, 7]])]
    #[case::identity(2, 1, 1, &[[1, 2, 3], [4, 5, 6]], &[[1, 2, 3], [4, 5, 6]])]
    #[case::eighth(3, 3, 8, &[[9, 0, 0]; 9], &[[9, 0, 0]])]
    fn box_downscale_rounds_half_up(
        #[case] w: u32,
        #[case] h: u32,
        #[case] d: u32,
        #[case] px: &[[u8; 3]],
        #[case] want: &[[u8; 3]],
    ) {
        let data: Vec<u8> = px.iter().flatten().copied().collect();
        let (ow, oh, out) = box_downscale_rgb8(w, h, &data, d).unwrap();
        assert_eq!((ow, oh), (w.div_ceil(d), h.div_ceil(d)));
        let want: Vec<u8> = want.iter().flatten().copied().collect();
        assert_eq!(out, want);
    }

    /// Data of another size than the image, or a factor of 0, is refused.
    #[test]
    fn box_downscale_refuses_a_short_image() {
        assert!(box_downscale_rgb8(2, 2, &[0; 11], 2).is_none());
        assert!(box_downscale_rgb8(2, 2, &[0; 12], 0).is_none());
        assert_eq!(box_downscale_rgb8(0, 3, &[], 2), Some((0, 2, Vec::new())));
    }

    /// The former loop: per output pixel, its box summed in 64 bits.
    fn old_box_downscale(width: u32, height: u32, data: &[u8], d: u32) -> Vec<u8> {
        let (w, h) = (width.div_ceil(d), height.div_ceil(d));
        let mut out = vec![0u8; (w * h * 3) as usize];
        for oy in 0..h {
            let (y0, y1) = (oy * d, (oy * d).saturating_add(d).min(height));
            for ox in 0..w {
                let (x0, x1) = (ox * d, (ox * d).saturating_add(d).min(width));
                let mut acc = [0u64; 3];
                for y in y0..y1 {
                    let from = ((y * width + x0) * 3) as usize;
                    let to = ((y * width + x1) * 3) as usize;
                    for p in data[from..to].as_chunks::<3>().0 {
                        for c in 0..3 {
                            acc[c] += u64::from(p[c]);
                        }
                    }
                }
                let n = u64::from(y1 - y0) * u64::from(x1 - x0);
                let o = ((oy * w + ox) * 3) as usize;
                for (c, sum) in acc.into_iter().enumerate() {
                    out[o + c] = ((sum + n / 2) / n) as u8;
                }
            }
        }
        out
    }

    /// Random images of every size up to 19 x 7 and some larger, factors 1 to 9 and some
    /// larger than the image: the former loop's bytes, the edge boxes too.
    #[test]
    fn box_downscale_matches_the_former_loop() {
        let mut rng = Rng::new(0xb0c5);
        let sizes = (1..=19).flat_map(|w| (1..=7).map(move |h| (w, h)));
        for (w, h) in sizes.chain([(64, 64), (100, 37), (513, 3), (3, 300)]) {
            let data: Vec<u8> = (0..w * h * 3).map(|_| rng.next_u64() as u8).collect();
            for d in (1..=9).chain([16, 31, 64, 1000]) {
                let (_, _, out) = box_downscale_rgb8(w, h, &data, d).unwrap();
                assert_eq!(out, old_box_downscale(w, h, &data, d), "{w} x {h} by {d}");
            }
        }
        // the largest sums: every byte 255, rounding at the top
        let data = vec![255u8; 77 * 41 * 3];
        for d in [2, 3, 7, 8, 64] {
            let (_, _, out) = box_downscale_rgb8(77, 41, &data, d).unwrap();
            assert!(out.iter().all(|&b| b == 255), "by {d}");
        }
    }

    /// The former loop against the new one on a 512 x 512 tile. Run, not asserted:
    /// `cargo test --release -p lamelle --lib box_downscale_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing"]
    fn box_downscale_timing() {
        let mut rng = Rng::new(3);
        let data: Vec<u8> = (0..512 * 512 * 3).map(|_| rng.next_u64() as u8).collect();
        for d in [2u32, 4, 8, 3] {
            let best = |f: &dyn Fn() -> Vec<u8>| {
                let mut best = f64::MAX;
                for _ in 0..30 {
                    let t = std::time::Instant::now();
                    for _ in 0..10 {
                        std::hint::black_box(f());
                    }
                    best = best.min(t.elapsed().as_secs_f64() * 1e6 / 10.0);
                }
                best
            };
            let old = best(&|| old_box_downscale(512, 512, std::hint::black_box(&data), d));
            let new = best(&|| {
                box_downscale_rgb8(512, 512, std::hint::black_box(&data), d)
                    .unwrap()
                    .2
            });
            println!("box by {d}: former {old:.1} us, new {new:.1} us");
        }
    }
}
