//! Pixel layouts: how a decoded chunk stores its samples, the formats a caller reads, and the
//! conversion between the two.

/// The type of one sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleType {
    U8,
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Color {
    Gray,
    Rgb,
    Rgba,
}

/// The samples of a decoded chunk: interleaved, rows packed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SampleLayout {
    pub channels: u8,
    pub sample: SampleType,
    pub color: Color,
}

impl SampleLayout {
    /// Three bytes a pixel, red, green, blue: what every reader decodes today.
    pub const RGB8: Self = SampleLayout {
        channels: 3,
        sample: SampleType::U8,
        color: Color::Rgb,
    };
    pub const GRAY8: Self = SampleLayout {
        channels: 1,
        sample: SampleType::U8,
        color: Color::Gray,
    };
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
        PixelFormat::Rgba8 => {
            for (d, &[r, g, b]) in dst.as_chunks_mut::<4>().0.iter_mut().zip(px) {
                *d = [r, g, b, 255];
            }
        }
        PixelFormat::Bgra8 => {
            for (d, &[r, g, b]) in dst.as_chunks_mut::<4>().0.iter_mut().zip(px) {
                *d = [b, g, r, 255];
            }
        }
        _ => return false,
    }
    true
}

/// RGB8 pixels of a `width` x `height` image shrunk by `d` on each side: each pixel the mean of
/// its `d` x `d` box, rounded half up, the edge boxes over the pixels they hold. The image is
/// `ceil(width / d)` x `ceil(height / d)`. `None` when `data` is not `width * height` pixels or
/// `d` is 0.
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
    let width_px = usize::try_from(width).ok()?;
    let mut out = vec![0u8; n_out];
    for oy in 0..h {
        let y0 = oy * d;
        let y1 = y0.saturating_add(d).min(height);
        for ox in 0..w {
            let x0 = ox * d;
            let x1 = x0.saturating_add(d).min(width);
            let mut acc = [0u64; 3];
            for y in y0..y1 {
                // inside `data`: y < height, x0 < x1 <= width
                let row = usize::try_from(y).ok()?.checked_mul(width_px)?;
                let from = row.checked_add(usize::try_from(x0).ok()?)?.checked_mul(3)?;
                let to = row.checked_add(usize::try_from(x1).ok()?)?.checked_mul(3)?;
                for p in data.get(from..to)?.as_chunks::<3>().0 {
                    acc[0] += u64::from(p[0]);
                    acc[1] += u64::from(p[1]);
                    acc[2] += u64::from(p[2]);
                }
            }
            // at least one pixel: x0 < width and y0 < height
            let n = u64::from(y1 - y0) * u64::from(x1 - x0);
            let o = usize::try_from(u64::from(oy) * u64::from(w) + u64::from(ox))
                .ok()?
                .checked_mul(3)?;
            for (c, sum) in acc.into_iter().enumerate() {
                // a mean of bytes: at most 255
                *out.get_mut(o + c)? = u8::try_from((sum + n / 2) / n).unwrap_or(u8::MAX);
            }
        }
    }
    Some((w, h, out))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
