//! Resizing the regions read to their Deep Zoom tile size (`fast_image_resize`, SIMD).

use fast_image_resize::{
    FilterType, PixelTrait, ResizeAlg, ResizeOptions, Resizer,
    images::{TypedImage, TypedImageRef},
    pixels::{U8x3, U8x4},
};

use crate::core::pixel::PixelFormat;

use super::options::ResizeFilter;

/// Pixels a resize takes and returns. Only RGB and RGBA: Deep Zoom tiles are those two.
#[derive(Clone)]
pub(crate) struct Image {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub data: Vec<u8>,
}

/// `src` resized to `width` x `height` with `options`, through the resizer of its pixel type
/// alone: RGB and RGBA (the other formats are refused), so that the resizers of the pixel types
/// Deep Zoom never makes are not built in (the browser module's size).
fn resize_as(src: View<'_>, width: u32, height: u32, options: &ResizeOptions) -> Option<Vec<u8>> {
    match src.format {
        PixelFormat::Rgb8 => resize_typed::<U8x3>(src, width, height, options),
        PixelFormat::Rgba8 => resize_typed::<U8x4>(src, width, height, options),
        _ => None,
    }
}

fn resize_typed<P: PixelTrait>(
    src: View<'_>,
    width: u32,
    height: u32,
    options: &ResizeOptions,
) -> Option<Vec<u8>> {
    let from = TypedImageRef::<P>::from_buffer(src.width, src.height, src.data).ok()?;
    let len = usize::try_from(u64::from(width) * u64::from(height))
        .ok()?
        .checked_mul(P::size())?;
    let mut data = vec![0; len];
    let mut dst = TypedImage::<P>::from_buffer(width, height, &mut data).ok()?;
    Resizer::new().resize_typed(&from, &mut dst, options).ok()?;
    Some(data)
}

impl ResizeFilter {
    fn algorithm(self) -> ResizeAlg {
        let filter = match self {
            ResizeFilter::Nearest => return ResizeAlg::Nearest,
            ResizeFilter::Box => FilterType::Box,
            ResizeFilter::Bilinear => FilterType::Bilinear,
            ResizeFilter::Hamming => FilterType::Hamming,
            ResizeFilter::CatmullRom => FilterType::CatmullRom,
            ResizeFilter::Mitchell => FilterType::Mitchell,
            ResizeFilter::Gaussian => FilterType::Gaussian,
            ResizeFilter::Lanczos3 => FilterType::Lanczos3,
        };
        ResizeAlg::Convolution(filter)
    }
}

/// Pixels a resize reads: `data` holds `width` x `height` pixels of `format`.
#[derive(Clone, Copy)]
pub(crate) struct View<'a> {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub data: &'a [u8],
}

#[cfg(test)]
impl Image {
    fn view(&self) -> View<'_> {
        View {
            width: self.width,
            height: self.height,
            format: self.format,
            data: &self.data,
        }
    }
}

/// `image` resized to `width` x `height` (returned as is when it has that size); `None` for a
/// format other than RGB and RGBA, pixels that do not fill the image, or a size of 0.
#[cfg(test)]
fn resize(image: Image, width: u32, height: u32, filter: ResizeFilter) -> Option<Image> {
    if (image.width, image.height) == (width, height) {
        return Some(image);
    }
    resize_view(image.view(), width, height, filter)
}

/// [`resize`] of borrowed pixels: the same pixels, copied when the size is already right.
pub(super) fn resize_view(
    src: View<'_>,
    width: u32,
    height: u32,
    filter: ResizeFilter,
) -> Option<Image> {
    if (src.width, src.height) == (width, height) {
        return Some(Image {
            width,
            height,
            format: src.format,
            data: src.data.to_vec(),
        });
    }
    if width == 0 || height == 0 || src.width == 0 || src.height == 0 {
        return None;
    }
    // RGBA: alpha is multiplied in before and divided out after (the default), so transparent
    // pixels do not bleed their colour into their neighbours
    let data = resize_as(
        src,
        width,
        height,
        &ResizeOptions::new().resize_alg(filter.algorithm()),
    )?;
    Some(Image {
        width,
        height,
        format: src.format,
        data,
    })
}

/// The part `crop` (left, top, width, height, fractional) of `image` resized to `width` x
/// `height`; `None` for a crop outside the image.
#[cfg(test)]
fn resize_crop(
    image: Image,
    crop: [f64; 4],
    width: u32,
    height: u32,
    filter: ResizeFilter,
) -> Option<Image> {
    resize_crop_view(image.view(), crop, width, height, filter)
}

/// Whether `crop` (left, top, width, height, fractional) lies inside an image of `image_width`
/// x `image_height` and has a target of `width` x `height` to be resized to: what
/// [`resize_crop`] needs.
pub(super) fn crop_inside(
    crop: [f64; 4],
    image_width: u32,
    image_height: u32,
    width: u32,
    height: u32,
) -> bool {
    let [left, top, w, h] = crop;
    left >= 0.0
        && top >= 0.0
        && w > 0.0
        && h > 0.0
        && left + w <= f64::from(image_width)
        && top + h <= f64::from(image_height)
        && width > 0
        && height > 0
}

/// [`resize_crop`] of borrowed pixels.
pub(super) fn resize_crop_view(
    src: View<'_>,
    crop: [f64; 4],
    width: u32,
    height: u32,
    filter: ResizeFilter,
) -> Option<Image> {
    if !crop_inside(crop, src.width, src.height, width, height) {
        return None;
    }
    let [left, top, w, h] = crop;
    let format = src.format;
    let data = resize_as(
        src,
        width,
        height,
        &ResizeOptions::new()
            .resize_alg(filter.algorithm())
            .crop(left, top, w, h),
    )?;
    Some(Image {
        width,
        height,
        format,
        data,
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn uniform(width: u32, height: u32, format: PixelFormat) -> Image {
        let px: &[u8] = match format {
            PixelFormat::Rgb8 => &[200, 120, 40],
            PixelFormat::Rgba8 => &[200, 120, 40, 255],
            _ => &[200, 120, 40],
        };
        Image {
            width,
            height,
            format,
            data: px.repeat((width * height) as usize),
        }
    }

    fn parts(i: &Image) -> (u32, u32, PixelFormat, &[u8]) {
        (i.width, i.height, i.format, &i.data)
    }

    #[test]
    fn resize_keeps_the_size_or_resizes() {
        let image = Image {
            width: 4,
            height: 2,
            format: PixelFormat::Rgba8,
            data: [200, 200, 200, 255].repeat(4 * 2),
        };
        let same = resize(image.clone(), 4, 2, ResizeFilter::Lanczos3).unwrap();
        assert_eq!(same.data, image.data);
        let half = resize(image, 2, 1, ResizeFilter::Lanczos3).unwrap();
        assert_eq!(
            (half.width, half.height, half.format),
            (2, 1, PixelFormat::Rgba8)
        );
        assert_eq!(half.data, [200, 200, 200, 255].repeat(2));
    }

    /// A uniform image stays uniform through every filter, down, up and to one pixel, in both
    /// pixel formats.
    #[rstest]
    fn uniform_images_stay_uniform(
        #[values(
            ResizeFilter::Nearest,
            ResizeFilter::Box,
            ResizeFilter::Bilinear,
            ResizeFilter::Hamming,
            ResizeFilter::CatmullRom,
            ResizeFilter::Mitchell,
            ResizeFilter::Gaussian,
            ResizeFilter::Lanczos3
        )]
        filter: ResizeFilter,
        #[values(PixelFormat::Rgb8, PixelFormat::Rgba8)] format: PixelFormat,
        #[values((7, 5, 3, 2), (1, 1, 3, 3), (9, 4, 1, 1), (2, 2, 255, 1))] sizes: (
            u32,
            u32,
            u32,
            u32,
        ),
    ) {
        let (w, h, tw, th) = sizes;
        let out = resize(uniform(w, h, format), tw, th, filter).unwrap();
        assert_eq!(
            parts(&out),
            parts(&uniform(tw, th, format)),
            "{filter:?} {format:?} {sizes:?}"
        );
    }

    /// Nearest picks source pixels: a 4 x 1 ramp halved keeps two of its values.
    #[test]
    fn nearest_picks_source_pixels() {
        let image = Image {
            width: 4,
            height: 1,
            format: PixelFormat::Rgb8,
            data: vec![0, 0, 0, 10, 10, 10, 20, 20, 20, 30, 30, 30],
        };
        let out = resize(image.clone(), 2, 1, ResizeFilter::Nearest).unwrap();
        assert_eq!(out.data.len(), 6);
        assert!(
            out.data
                .chunks(3)
                .all(|p| [0u8, 10, 20, 30].contains(&p[0]))
        );
        // the same size: the image itself
        assert_eq!(
            parts(&resize(image.clone(), 4, 1, ResizeFilter::Nearest).unwrap()),
            parts(&image)
        );
    }

    #[test]
    fn crops_inside_the_image_only() {
        let image = Image {
            width: 4,
            height: 4,
            format: PixelFormat::Rgb8,
            data: [90, 90, 90].repeat(16),
        };
        let t = resize_crop(
            image.clone(),
            [0.5, 0.25, 3.0, 3.5],
            2,
            2,
            ResizeFilter::Lanczos3,
        )
        .unwrap();
        assert_eq!((t.width, t.height), (2, 2));
        assert_eq!(t.data, [90, 90, 90].repeat(4));
    }

    #[rstest]
    #[case::negative_left([-0.1, 0.0, 2.0, 2.0], 2, 2)]
    #[case::too_wide([0.0, 0.0, 4.5, 2.0], 2, 2)]
    #[case::past_the_corner([3.0, 3.0, 1.5, 1.0], 2, 2)]
    #[case::zero_width([0.0, 0.0, 0.0, 1.0], 2, 2)]
    #[case::nan_left([f64::NAN, 0.0, 1.0, 1.0], 2, 2)]
    #[case::nan_width([0.0, 0.0, f64::NAN, 1.0], 2, 2)]
    #[case::infinite_height([0.0, 0.0, 1.0, f64::INFINITY], 2, 2)]
    #[case::negative_height([0.0, 1.0, 1.0, -1.0], 2, 2)]
    #[case::zero_target_width([0.0, 0.0, 2.0, 2.0], 0, 2)]
    #[case::zero_target_height([0.0, 0.0, 2.0, 2.0], 2, 0)]
    fn crops_outside_the_image_are_refused(
        #[case] crop: [f64; 4],
        #[case] width: u32,
        #[case] height: u32,
    ) {
        let image = uniform(4, 4, PixelFormat::Rgb8);
        assert!(resize_crop(image, crop, width, height, ResizeFilter::Box).is_none());
    }

    /// The crop of the whole image, at its size: the image's pixels.
    #[rstest]
    #[case::whole([0.0, 0.0, 4.0, 4.0])]
    #[case::the_last_pixel([3.0, 3.0, 1.0, 1.0])]
    fn crops_on_the_edges_are_accepted(#[case] crop: [f64; 4]) {
        let image = uniform(4, 4, PixelFormat::Rgba8);
        let out = resize_crop(image, crop, 2, 3, ResizeFilter::Bilinear).unwrap();
        assert_eq!(parts(&out), parts(&uniform(2, 3, PixelFormat::Rgba8)));
    }

    /// An image holding fewer bytes than its size says: no crop, no panic.
    #[test]
    fn crops_of_short_images_are_refused() {
        let mut image = uniform(4, 4, PixelFormat::Rgb8);
        image.data.truncate(40);
        assert!(resize_crop(image, [0.0, 0.0, 2.0, 2.0], 2, 2, ResizeFilter::Box).is_none());
    }

    /// A borrowed image resizes to the pixels of the owned one, with and without a crop, and a
    /// short one is refused without a panic.
    #[test]
    fn views_resize_as_images_do() {
        let image = Image {
            width: 5,
            height: 3,
            format: PixelFormat::Rgba8,
            data: (0..60u8).map(|v| v.wrapping_mul(37)).collect(),
        };
        let owned = resize(image.clone(), 2, 2, ResizeFilter::Lanczos3).unwrap();
        let viewed = resize_view(image.view(), 2, 2, ResizeFilter::Lanczos3).unwrap();
        assert_eq!(parts(&owned), parts(&viewed));
        let crop = [0.5, 0.5, 4.0, 2.0];
        let owned = resize_crop(image.clone(), crop, 3, 1, ResizeFilter::Box).unwrap();
        let viewed = resize_crop_view(image.view(), crop, 3, 1, ResizeFilter::Box).unwrap();
        assert_eq!(parts(&owned), parts(&viewed));
        let short = View {
            data: &image.data[..59],
            ..image.view()
        };
        assert!(resize_view(short, 2, 2, ResizeFilter::Box).is_none());
        assert!(resize_view(image.view(), 0, 2, ResizeFilter::Box).is_none());
    }
}
