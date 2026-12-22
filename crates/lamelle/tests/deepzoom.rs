//! Deep Zoom pyramids (feature `deepzoom`): on files written here, and on real slides (ignored
//! by default, `LAMELLE_TEST_DATA`), where every tile region must be the one the reference
//! algorithm below computes.

use std::path::PathBuf;

use lamelle_core::{
    Error, Image, PixelFormat, ReadRequest, Slide,
    core::{error::InvalidRequest, task::block_on},
    deepzoom::{DeepZoom, DeepZoomOptions, LevelSelection, TileRegion},
};
use lamelle_testkit::slides::{TempDir, pixel, tiled_tiff, write_tiff};
use rstest::rstest;

/// FNV-1a of the bytes: equal pixels, equal hashes.
fn hash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &v| {
        (h ^ u64::from(v)).wrapping_mul(0x100_0000_01b3)
    })
}

/// The real slide `rel` under `LAMELLE_TEST_DATA`, or the repository's `tests/data`. A test that
/// asks for it fails when it is absent: those tests are ignored by default.
fn slide_path(rel: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let bases = std::env::var_os("LAMELLE_TEST_DATA")
        .map(PathBuf::from)
        .into_iter()
        .chain([root.join("tests/data")]);
    bases
        .map(|b| b.join(rel))
        .find(|p| p.exists())
        .unwrap_or_else(|| panic!("{rel} not found under LAMELLE_TEST_DATA or tests/data"))
}

/// The pixels of a window of `level`, read as RGB.
fn read(s: &Slide, level: usize, x: i64, y: i64, w: u32, h: u32) -> Image {
    s.read(ReadRequest::at_level(level, x, y, w, h)).unwrap()
}

/// A tile region as a tuple: `TileRegion` is built by the library only.
fn parts(r: TileRegion) -> (usize, i64, i64, u32, u32, u32, u32) {
    (
        r.level,
        r.x,
        r.y,
        r.width,
        r.height,
        r.tile_width,
        r.tile_height,
    )
}

#[test]
fn full_resolution_tiles_are_the_slide_pixels() {
    let (p, _dir) = write_tiff("dz", 1000, 600, 128);
    let s = Slide::open(&p).unwrap();
    let dz = DeepZoom::new(&s, DeepZoomOptions::default().with_overlap(1)).unwrap();
    assert_eq!(dz.level_count(), 11);
    assert_eq!(dz.level_dimensions()[10], (1000, 600));
    assert_eq!(dz.level_dimensions()[0], (1, 1));
    assert_eq!(dz.level_tiles()[10], (4, 3));
    assert_eq!(
        dz.tile_count(),
        dz.level_tiles().iter().map(|(c, r)| c * r).sum::<u64>()
    );
    // an inner tile of the last level: 1:1, overlap on both sides
    let t = dz.tile(10, 1, 1).unwrap();
    assert_eq!((t.width(), t.height()), (256, 256));
    assert_eq!(t.as_bytes(), read(&s, 0, 253, 253, 256, 256).as_bytes());
    assert_eq!(&t.as_bytes()[..3], &pixel(253, 253));
    // the level below: half the size, read from level 0 and resized
    let r = dz.tile_region(9, 1, 1).unwrap();
    assert_eq!(parts(r), (0, 506, 506, 494, 94, 247, 47));
    let t = dz.tile(9, 1, 1).unwrap();
    assert_eq!(
        (t.width(), t.height(), t.as_bytes().len()),
        (247, 47, 247 * 47 * 3)
    );
    // the 1 x 1 level
    assert_eq!(dz.tile(0, 0, 0).unwrap().as_bytes().len(), 3);
    assert!(matches!(
        dz.tile(10, 4, 0),
        Err(Error::InvalidRequest(InvalidRequest::DeepZoomTile { .. }))
    ));
    assert!(matches!(
        dz.tile(11, 0, 0),
        Err(Error::InvalidRequest(InvalidRequest::DeepZoomLevel {
            level: 11,
            levels: 11,
            ..
        }))
    ));
}

#[test]
fn rgba_tiles() {
    let (p, _dir) = write_tiff("dz-rgba", 300, 200, 64);
    let s = Slide::open(&p).unwrap();
    let options = DeepZoomOptions::default().with_pixel_format(PixelFormat::Rgba8);
    let dz = DeepZoom::new(&s, options).unwrap();
    let top = dz.level_count() - 1;
    let t = dz.tile(top, 0, 0).unwrap();
    assert_eq!((t.width(), t.format()), (254, PixelFormat::Rgba8));
    assert_eq!(&t.as_bytes()[..4], &[0, 0, 0, 255]);
    let t = dz.tile(top - 1, 0, 0).unwrap();
    assert_eq!(
        (t.width(), t.height(), t.as_bytes().len()),
        (150, 100, 150 * 100 * 4)
    );
    assert!(t.as_bytes().as_chunks::<4>().0.iter().all(|p| p[3] == 255));
}

#[test]
fn async_tiles_match_blocking_tiles() {
    let (p, _dir) = write_tiff("dz-async", 1200, 900, 128);
    let s = Slide::open(&p).unwrap();
    let dz = DeepZoom::new(&s, DeepZoomOptions::default().with_overlap(1)).unwrap();
    let top = dz.level_count() - 1;
    for (level, col, row) in [(top, 2, 1), (top - 1, 1, 1), (top - 3, 0, 0), (0, 0, 0)] {
        let a = block_on(dz.tile_async(level, col, row)).unwrap();
        let b = dz.tile(level, col, row).unwrap();
        assert_eq!((a.width(), a.height()), (b.width(), b.height()));
        assert_eq!(
            hash(a.as_bytes()),
            hash(b.as_bytes()),
            "{level} {col},{row}"
        );
    }
}

/// The region tile (`col`, `row`) of Deep Zoom level `z` reads without bounds, computed the way
/// the services that used lamelle before this module computed it (deepzoom.py's geometry in level
/// coordinates, the coarsest native level within 1 %, as the default `FinerWithin(0.01)`). Each
/// step is spelt out, independently of the module's code.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the reference arithmetic, on real slide sizes"
)]
fn reference(
    s: &Slide,
    tile: u64,
    overlap: u64,
    z: usize,
    col: u64,
    row: u64,
) -> (usize, i64, i64, u32, u32, u32, u32) {
    let (mut w, mut h) = (s.levels()[0].width, s.levels()[0].height);
    let mut dims = vec![(w, h)];
    while w > 1 || h > 1 {
        w = w.div_ceil(2).max(1);
        h = h.div_ceil(2).max(1);
        dims.push((w, h));
    }
    dims.reverse();
    let l0_z_downsample = 2f64.powi((dims.len() - z - 1) as i32);
    let level = s
        .levels()
        .iter()
        .rposition(|l| l.downsample <= l0_z_downsample * 1.01)
        .unwrap_or(0);
    let native = s.levels()[level];
    let l_z_downsample = l0_z_downsample / native.downsample;
    let axis = |i: u64, size: u64, native: u64| {
        let n = size.div_ceil(tile);
        let tl = if i != 0 { overlap } else { 0 };
        let br = if i != n - 1 { overlap } else { 0 };
        let z_size = tile.min(size - tile * i) + tl + br;
        let l = (l_z_downsample * (tile * i - tl) as f64).floor() as u64;
        let l = l.min(native - 1);
        let len = (native - l)
            .min((l_z_downsample * z_size as f64).ceil() as u64)
            .max(1);
        (l as i64, len as u32, z_size as u32)
    };
    let (x, width, tile_width) = axis(col, dims[z].0, native.width);
    let (y, height, tile_height) = axis(row, dims[z].1, native.height);
    (level, x, y, width, height, tile_width, tile_height)
}

/// Every tile region of every level against [`reference`], then a few tiles read.
fn check_slide(rel: &str) {
    let s = Slide::open(slide_path(rel)).unwrap();
    for (tile, overlap) in [(254, 0), (254, 1), (512, 0)] {
        let options = DeepZoomOptions::default()
            .with_tile_size(tile)
            .with_overlap(overlap);
        let dz = DeepZoom::new(&s, options).unwrap();
        for (z, &(cols, rows)) in dz.level_tiles().iter().enumerate() {
            for row in 0..rows {
                for col in 0..cols {
                    assert_eq!(
                        parts(dz.tile_region(z, col, row).unwrap()),
                        reference(&s, u64::from(tile), u64::from(overlap), z, col, row),
                        "{rel} tile {tile} overlap {overlap}: level {z} tile {col},{row}"
                    );
                }
            }
        }
        let top = dz.level_count() - 1;
        let (cols, rows) = dz.level_tiles()[top - 3];
        for (z, col, row) in [(top, 5, 7), (top - 2, 1, 1), (top - 3, cols - 1, rows - 1)] {
            let r = dz.tile_region(z, col, row).unwrap();
            let t = dz.tile(z, col, row).unwrap();
            assert_eq!((t.width(), t.height()), (r.tile_width, r.tile_height));
            if (r.width, r.height) == (r.tile_width, r.tile_height) {
                let read = read(&s, r.level, r.x, r.y, r.width, r.height);
                assert_eq!(hash(t.as_bytes()), hash(read.as_bytes()));
            }
        }
    }
}

#[rstest]
#[case::aperio("aperio/CMU-2.svs")]
#[case::leica("fmt/scn0.scn")]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn tile_regions_of_real_slides(#[case] rel: &str) {
    check_slide(rel);
}

#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn leica_limit_bounds() {
    let s = Slide::open(slide_path("fmt/scn0.scn")).unwrap();
    let prop = |k: &str| -> i64 {
        s.properties()[&format!("openslide.bounds-{k}")]
            .parse()
            .unwrap()
    };
    let (bx, by, bw, bh) = (prop("x"), prop("y"), prop("width"), prop("height"));
    let options = DeepZoomOptions::default()
        .with_limit_bounds(true)
        .with_level_selection(LevelSelection::Finer);
    let dz = DeepZoom::new(&s, options).unwrap();
    let top = dz.level_count() - 1;
    assert_eq!(
        dz.level_dimensions()[top],
        (u64::try_from(bw).unwrap(), u64::try_from(bh).unwrap())
    );
    let r = dz.tile_region(top, 0, 0).unwrap();
    assert_eq!((r.level, r.x, r.y), (0, bx, by));
    let (cols, rows) = dz.level_tiles()[top];
    let r = dz.tile_region(top, cols - 1, rows - 1).unwrap();
    assert_eq!(
        (r.x + i64::from(r.width), r.y + i64::from(r.height)),
        (bx + bw, by + bh)
    );
    let t = dz.tile(top, cols / 2, rows / 2).unwrap();
    assert_eq!((t.width(), t.height()), (254, 254));
}

/// Peak signal-to-noise ratio of `a` against `b` (8-bit samples): infinite when equal.
#[allow(
    clippy::cast_precision_loss,
    reason = "a sample count as a double, for a mean"
)]
fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let se: f64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| (f64::from(x) - f64::from(y)).powi(2))
        .sum();
    let mse = se / a.len().max(1) as f64;
    10.0 * (255.0f64.powi(2) / mse).log10()
}

/// Tiles of a slide whose levels do not decode reduced (uncompressed tiles) are the full
/// decode's, byte for byte.
#[test]
fn reduced_decode_falls_back_where_tiles_do_not_scale() {
    let (p, _dir) = write_tiff("dz-reduced", 1000, 600, 128);
    let s = Slide::open(&p).unwrap();
    let full = DeepZoom::new(&s, DeepZoomOptions::default()).unwrap();
    let reduced = DeepZoom::new(&s, DeepZoomOptions::default().with_reduced_decode(true)).unwrap();
    let top = full.level_count() - 1;
    for (z, col, row) in [(top - 1, 1, 1), (top - 2, 0, 0), (top - 3, 0, 0)] {
        let (a, b) = (
            full.tile(z, col, row).unwrap(),
            reduced.tile(z, col, row).unwrap(),
        );
        assert_eq!(hash(a.as_bytes()), hash(b.as_bytes()), "level {z}");
    }
}

/// Reduced decoding on a real slide: every level read from a native level at least twice as
/// fine gives tiles of the same size as the full decode, within `min_psnr` dB of its pixels;
/// the others are the same bytes.
fn check_reduced(rel: &str, min_psnr: f64) {
    let s = Slide::open(slide_path(rel)).unwrap();
    for (tile, overlap) in [(254, 1), (512, 0)] {
        let options = DeepZoomOptions::default()
            .with_tile_size(tile)
            .with_overlap(overlap);
        let full = DeepZoom::new(&s, options).unwrap();
        let reduced = DeepZoom::new(&s, options.with_reduced_decode(true)).unwrap();
        for z in (full.level_count().saturating_sub(8)..full.level_count()).rev() {
            let (cols, rows) = full.level_tiles()[z];
            for (col, row) in [(cols / 2, rows / 2), (0, 0), (cols - 1, rows - 1)] {
                let r = full.tile_region(z, col, row).unwrap();
                let (a, b) = (
                    full.tile(z, col, row).unwrap(),
                    reduced.tile(z, col, row).unwrap(),
                );
                assert_eq!(
                    (a.width(), a.height()),
                    (b.width(), b.height()),
                    "{rel} {z}"
                );
                let ratio = (f64::from(r.width) / f64::from(r.tile_width))
                    .min(f64::from(r.height) / f64::from(r.tile_height));
                if ratio < 2.0 {
                    assert_eq!(hash(a.as_bytes()), hash(b.as_bytes()), "{rel} level {z}");
                    continue;
                }
                let q = psnr(a.as_bytes(), b.as_bytes());
                eprintln!("{rel} tile {tile} level {z} ({col},{row}) x{ratio:.2}: {q:.1} dB");
                assert!(q >= min_psnr, "{rel} level {z} ({col},{row}): {q:.1} dB");
            }
        }
    }
}

/// One case a slide: they run at once. JPEG 2000's reduced decode keeps the wavelet's low band,
/// further from a box filter than JPEG's scaled DCT: one tile of the Aperio JPEG 2000 slide is at
/// 29.9 dB.
#[rstest]
#[case::aperio("aperio/CMU-2.svs", 30.0)]
#[case::aperio_jpeg2000("aperio-j2k/JP2K-33003-1.svs", 29.0)]
#[case::leica("fmt/scn0.scn", 30.0)]
#[case::dicom("fmt/dcm0", 30.0)]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn reduced_decode_of_real_slides(#[case] rel: &str, #[case] min_psnr: f64) {
    check_reduced(rel, min_psnr);
}

#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn async_reduced_tiles_match_blocking_ones() {
    let s = Slide::open(slide_path("aperio/CMU-2.svs")).unwrap();
    let options = DeepZoomOptions::default().with_reduced_decode(true);
    let dz = DeepZoom::new(&s, options).unwrap();
    let top = dz.level_count() - 1;
    for (z, col, row) in [(top - 1, 40, 30), (top - 3, 7, 5), (top - 4, 0, 0)] {
        let a = block_on(dz.tile_async(z, col, row)).unwrap();
        let b = dz.tile(z, col, row).unwrap();
        assert_eq!((a.width(), a.height()), (b.width(), b.height()));
        assert_eq!(hash(a.as_bytes()), hash(b.as_bytes()), "{z} {col},{row}");
    }
}

/// A smooth single-level slide (no reduced levels): `w` x `h`, 256 px uncompressed tiles.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "sines scaled into a byte"
)]
fn smooth_tiff(name: &str, w: u32, h: u32) -> (PathBuf, TempDir) {
    let t = 256;
    let bytes = tiled_tiff(w, h, t, &[], |c, r| {
        let mut d = Vec::with_capacity((t * t * 3) as usize);
        for y in 0..t {
            for x in 0..t {
                let (gx, gy) = (f64::from(c * t + x), f64::from(r * t + y));
                d.extend_from_slice(&[
                    (128.0 + 100.0 * (gx / 97.0).sin()) as u8,
                    (128.0 + 100.0 * (gy / 61.0).cos()) as u8,
                    (128.0 + 80.0 * ((gx + gy) / 143.0).sin()) as u8,
                ]);
            }
        }
        d
    });
    let dir = TempDir::new(name);
    let p = dir.0.join("smooth.tif");
    std::fs::write(&p, bytes).unwrap();
    (p, dir)
}

/// `image` resized in one step, as the library resizes a tile read whole.
fn lanczos(image: Image, width: u32, height: u32) -> Vec<u8> {
    use fast_image_resize::{
        FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images::Image as FirImage,
    };
    if (image.width(), image.height()) == (width, height) {
        return image.into_bytes();
    }
    let pt = match image.format() {
        PixelFormat::Rgba8 => PixelType::U8x4,
        _ => PixelType::U8x3,
    };
    let (w, h) = (image.width(), image.height());
    let src = FirImage::from_vec_u8(w, h, image.into_bytes(), pt).unwrap();
    let mut dst = FirImage::new(width, height, pt);
    let alg = ResizeAlg::Convolution(FilterType::Lanczos3);
    Resizer::new()
        .resize(&src, &mut dst, &ResizeOptions::new().resize_alg(alg))
        .unwrap();
    dst.into_vec()
}

/// The tile as it was made before composed levels: its region read whole, resized once.
fn direct(s: &Slide, dz: &DeepZoom, z: usize, col: u64, row: u64) -> Vec<u8> {
    let r = dz.tile_region(z, col, row).unwrap();
    let format = dz.options().pixel_format;
    let read = s
        .read(ReadRequest::at_level(r.level, r.x, r.y, r.width, r.height).with_format(format))
        .unwrap();
    lanczos(read, r.tile_width, r.tile_height)
}

/// The levels made from the next finer level are those above the coarsest native one but the
/// first; their tiles are within `min_psnr` dB of the direct read's (`min_edge` for the last row
/// and column, where the native level's size, rounded down, is stretched over the last block
/// of each level instead of the last tile), the other levels' are the same bytes.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "level numbers of a pyramid as powers of two"
)]
fn check_composed(s: &Slide, label: &str, min_psnr: f64, min_edge: f64, setting: (u32, u32)) {
    let (tile, overlap) = setting;
    let coarsest = s.levels().last().unwrap().downsample;
    let (mut worst, mut worst_edge) = (f64::INFINITY, f64::INFINITY);
    let options = DeepZoomOptions::default()
        .with_tile_size(tile)
        .with_overlap(overlap)
        .with_composed_levels(true);
    let dz = DeepZoom::new(s, options).unwrap();
    let n = dz.level_count();
    let mut tiles = 0;
    for z in (0..n).rev() {
        let z_downsample = 2f64.powi((n - 1 - z) as i32);
        // the first level above the coarsest native one is read, the coarser ones composed
        assert_eq!(
            dz.composed(z),
            z_downsample > 3.0 * coarsest,
            "{label}: level {z}"
        );
        let (cols, rows) = dz.level_tiles()[z];
        if !dz.composed(z) {
            // the levels around the coarsest native one: unchanged
            if z_downsample >= coarsest / 2.0 {
                for (col, row) in [(0, 0), (cols - 1, rows - 1)] {
                    let t = dz.tile(z, col, row).unwrap();
                    assert_eq!(hash(t.as_bytes()), hash(&direct(s, &dz, z, col, row)));
                }
            }
            continue;
        }
        for row in 0..rows {
            for col in 0..cols {
                if tiles >= 64 && (col, row) != (cols - 1, rows - 1) {
                    continue;
                }
                tiles += 1;
                let r = dz.tile_region(z, col, row).unwrap();
                let t = dz.tile(z, col, row).unwrap();
                assert_eq!((t.width(), t.height()), (r.tile_width, r.tile_height));
                let q = psnr(t.as_bytes(), &direct(s, &dz, z, col, row));
                let (w, min) = if col == cols - 1 || row == rows - 1 {
                    (&mut worst_edge, min_edge)
                } else {
                    (&mut worst, min_psnr)
                };
                *w = w.min(q);
                assert!(
                    q >= min,
                    "{label} {tile}/{overlap} {z} ({col},{row}): {q:.1} dB"
                );
            }
        }
    }
    eprintln!(
        "{label} {tile}/{overlap}: composed tiles at least {worst:.1} dB from the direct reads, \
         {worst_edge:.1} dB on the last row and column"
    );
}

/// One case a tile size and overlap: they run at once.
#[rstest]
fn composed_levels_of_a_single_level_slide(
    #[values((254, 0), (254, 1), (512, 0))] setting: (u32, u32),
) {
    let (p, _dir) = smooth_tiff("dz-composed", 3000, 2000);
    let s = Slide::open(&p).unwrap();
    check_composed(&s, "smooth", 40.0, 30.0, setting);
}

/// One case a slide, tile size and overlap: they run at once.
#[rstest]
#[case::aperio("aperio/CMU-2.svs")]
#[case::ndpi("hamamatsu/OS-1.ndpi")]
#[case::mrxs("fmt/mrxs0.mrxs")]
#[case::dicom("fmt/dcm0")]
#[case::leica("fmt/scn0.scn")]
#[case::aperio_jpeg2000("aperio-j2k/JP2K-33003-1.svs")]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn composed_levels_of_real_slides(
    #[case] rel: &str,
    #[values((254, 0), (254, 1), (512, 0))] setting: (u32, u32),
) {
    let p = slide_path(rel);
    check_composed(&Slide::open(&p).unwrap(), rel, 35.0, 30.0, setting);
}

/// Tiles of composed levels are cut from blocks shared by every tile size and overlap: the
/// same pixels wherever they overlap, RGBA too.
#[test]
fn composed_tiles_agree_across_tile_sizes() {
    let (p, _dir) = smooth_tiff("dz-composed-sizes", 3000, 2000);
    let s = Slide::open(&p).unwrap();
    for format in [PixelFormat::Rgb8, PixelFormat::Rgba8] {
        let bpp = format.bytes_per_pixel();
        let options = DeepZoomOptions::default()
            .with_pixel_format(format)
            .with_composed_levels(true);
        let big = DeepZoom::new(&s, options.with_tile_size(1024)).unwrap();
        let small = DeepZoom::new(&s, options.with_tile_size(100).with_overlap(2)).unwrap();
        let z = (0..big.level_count())
            .rev()
            .find(|&z| big.composed(z))
            .unwrap();
        assert!(small.composed(z));
        let whole = big.tile(z, 0, 0).unwrap(); // 750 x 500: the whole level
        assert_eq!((whole.width(), whole.height()), (750, 500));
        if format == PixelFormat::Rgba8 {
            assert!(
                whole
                    .as_bytes()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[3] == 255)
            );
        }
        let t = small.tile(z, 3, 2).unwrap();
        assert_eq!((t.width(), t.height()), (104, 104));
        for y in 0..104usize {
            let row = &whole.as_bytes()[((198 + y) * 750 + 298) * bpp..][..104 * bpp];
            assert_eq!(
                &t.as_bytes()[y * 104 * bpp..][..104 * bpp],
                row,
                "{format:?} row {y}"
            );
        }
        // tile size 1: 1 px tiles of the same blocks
        let one = DeepZoom::new(&s, options.with_tile_size(1)).unwrap();
        let t = one.tile(z, 401, 333).unwrap();
        assert_eq!(
            t.as_bytes(),
            &whole.as_bytes()[(333 * 750 + 401) * bpp..][..bpp]
        );
    }
}

#[test]
fn thumbnails_fit_and_keep_the_aspect_ratio() {
    let (p, _dir) = smooth_tiff("dz-thumb", 3000, 2000);
    let s = Slide::open(&p).unwrap();
    let off = DeepZoom::new(&s, DeepZoomOptions::default()).unwrap();
    let on = DeepZoom::new(&s, DeepZoomOptions::default().with_composed_levels(true)).unwrap();
    for dz in [&off, &on] {
        for ((mw, mh), (w, h)) in [
            ((1024, 1024), (1024, 683)),
            ((100, 1000), (100, 67)),
            ((1000, 100), (150, 100)),
            ((1, 1), (1, 1)),
            ((3000, 2000), (3000, 2000)),
            ((4000, 4000), (3000, 2000)),
            ((u32::MAX, 2000), (3000, 2000)),
        ] {
            let t = dz.thumbnail(mw, mh).unwrap();
            assert_eq!(
                (t.width(), t.height(), t.format()),
                (w, h, PixelFormat::Rgb8),
                "{mw}x{mh}"
            );
            assert_eq!(t.as_bytes().len(), (w * h * 3) as usize);
        }
        // the full size is the slide
        let full = dz.thumbnail(4000, 4000).unwrap();
        assert_eq!(full.as_bytes(), read(&s, 0, 0, 0, 3000, 2000).as_bytes());
        for (mw, mh) in [(0, 100), (100, 0), (0, 0)] {
            assert!(matches!(
                dz.thumbnail(mw, mh),
                Err(Error::InvalidRequest(InvalidRequest::Settings(_)))
            ));
        }
    }
    // without composed levels (Slide::thumbnail's default), the slide resized at once
    let once = lanczos(read(&s, 0, 0, 0, 3000, 2000), 512, 341);
    let t = off.thumbnail(512, 512).unwrap();
    assert_eq!(hash(t.as_bytes()), hash(&once));
    assert_eq!(
        hash(t.as_bytes()),
        hash(s.thumbnail(512, 512).unwrap().as_bytes())
    );
    // composed: close to it
    let q = psnr(on.thumbnail(512, 512).unwrap().as_bytes(), &once);
    assert!(q > 40.0, "{q:.1} dB");
    for composed in [false, true] {
        let rgba = DeepZoom::new(
            &s,
            DeepZoomOptions::default()
                .with_pixel_format(PixelFormat::Rgba8)
                .with_composed_levels(composed),
        )
        .unwrap()
        .thumbnail(300, 300)
        .unwrap();
        assert_eq!(
            (rgba.width(), rgba.height(), rgba.format()),
            (300, 200, PixelFormat::Rgba8)
        );
    }
}

/// One case a slide: they run at once.
#[rstest]
#[case::aperio("aperio/CMU-2.svs")]
#[case::ndpi("hamamatsu/OS-1.ndpi")]
#[case::mrxs("fmt/mrxs0.mrxs")]
#[case::dicom("fmt/dcm0")]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the reference thumbnail arithmetic, on real slide sizes"
)]
fn thumbnails_of_real_slides(#[case] rel: &str) {
    let p = slide_path(rel);
    let s = Slide::open(&p).unwrap();
    let composed = DeepZoom::new(&s, DeepZoomOptions::default().with_composed_levels(true))
        .unwrap()
        .thumbnail(1024, 1024)
        .unwrap();
    let t = s.thumbnail(1024, 1024).unwrap();
    assert_eq!(
        (t.width(), t.height()),
        (composed.width(), composed.height())
    );
    let (w, h) = (s.levels()[0].width, s.levels()[0].height);
    let d = (w as f64 / 1024.0).max(h as f64 / 1024.0);
    assert_eq!(
        (t.width(), t.height()),
        ((w as f64 / d).round() as u32, (h as f64 / d).round() as u32)
    );
    // against OpenSlide's way: the best level for the downsample read whole, resized once
    let level = s.best_level(d);
    let l = s.levels()[level];
    let once = lanczos(
        read(&s, level, 0, 0, l.width as u32, l.height as u32),
        t.width(),
        t.height(),
    );
    for (name, t) in [("direct", &t), ("composed", &composed)] {
        let q = psnr(t.as_bytes(), &once);
        eprintln!(
            "{rel}: {name} thumbnail {}x{} {q:.1} dB from the level read whole",
            t.width(),
            t.height()
        );
        assert!(q > 30.0, "{rel} {name}: {q:.1} dB");
    }
}

/// Without composed levels (the default), every tile of every level, the overview levels
/// included, is its native region read whole and resized once: the same bytes. `composed` is false everywhere.
fn check_direct(s: &Slide, label: &str, setting: (u32, u32)) {
    let (tile, overlap) = setting;
    let options = DeepZoomOptions::default()
        .with_tile_size(tile)
        .with_overlap(overlap);
    let dz = DeepZoom::new(s, options).unwrap();
    let on = DeepZoom::new(s, options.with_composed_levels(true)).unwrap();
    let mut overview = 0;
    for z in 0..dz.level_count() {
        assert!(!dz.composed(z), "{label}: level {z}");
        overview += usize::from(on.composed(z));
        let (cols, rows) = dz.level_tiles()[z];
        let mut picks = vec![(0, 0), (cols / 2, rows / 2), (cols - 1, rows - 1)];
        picks.dedup();
        for (col, row) in picks {
            let t = dz.tile(z, col, row).unwrap();
            assert_eq!(
                hash(t.as_bytes()),
                hash(&direct(s, &dz, z, col, row)),
                "{label} {tile}/{overlap} level {z} ({col},{row})"
            );
        }
    }
    assert!(overview > 0, "{label}: no overview level to compare");
}

/// One case a tile size and overlap: they run at once.
#[rstest]
fn levels_are_read_directly_by_default(
    #[values((254, 0), (254, 1), (512, 0))] setting: (u32, u32),
) {
    let (p, _dir) = smooth_tiff("dz-direct", 3000, 2000);
    check_direct(&Slide::open(&p).unwrap(), "smooth", setting);
}

/// The same on real slides, one case a slide, tile size and overlap: they run at once.
#[rstest]
#[case::aperio("aperio/CMU-2.svs")]
#[case::ndpi("hamamatsu/OS-1.ndpi")]
#[case::mrxs("fmt/mrxs0.mrxs")]
#[case::dicom("fmt/dcm0")]
#[case::leica("fmt/scn0.scn")]
#[case::aperio_jpeg2000("aperio-j2k/JP2K-33003-1.svs")]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn levels_of_real_slides_are_read_directly_by_default(
    #[case] rel: &str,
    #[values((254, 0), (254, 1), (512, 0))] setting: (u32, u32),
) {
    let p = slide_path(rel);
    check_direct(&Slide::open(&p).unwrap(), rel, setting);
}
