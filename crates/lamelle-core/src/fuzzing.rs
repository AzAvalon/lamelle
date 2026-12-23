//! Entry points of the fuzz targets in `crates/lamelle-core/fuzz/` (feature `fuzzing`; not part
//! of the API, no stability promise). Errors are fine; a panic, a hang, a large allocation or an
//! error of kind [`ErrorKind::Internal`] (a panic the library caught) is a bug.
//!
//! - [`open_and_read`]: one driver opens a slide of files in memory, then the slide is read as a
//!   viewer reads it, on an engine of [`engine`] (low limits, small caches).
//! - The codec entry points ([`jpeg`], [`j2k`], [`jpegxr`], [`tiff_samples`], [`dicom_rle`]) and
//!   [`xml`] call the decoders and the XML parse with the arguments the formats give them. Their
//!   first bytes choose the mode and the sizes; the rest is the stream.
//!
//! The codec entry points take the inputs of the first codec targets (their seeds are in
//! `fuzz/seeds/<target>/`).

use std::sync::Arc;

use roxmltree::ParsingOptions;

use crate::{
    api::{Engine, Location, Slide},
    codecs::fuzz,
    core::{
        error::{ErrorKind, Result},
        io::{Dir, MemBlob, MemDir},
        limits::Limits,
        pixel::PixelFormat,
        size::ByteSize,
        source::JpegColor,
        task::block_on,
    },
    formats::{MAX_XML_NESTING, fuzz_driver, parse_xml},
};

/// The driver targets, in the order of the registry: the target's name, the path opened, and
/// the files of the slide. A slide of one file is the input itself; a slide of several takes
/// each file but the last as a 4-byte little-endian length and that many bytes, the last what
/// is left (the test kit's `bundle` layout without its first byte).
pub const DRIVER_TARGETS: &[(&str, &str, &[&str])] = &[
    ("dicom-series", "d", &["d/1.dcm", "d/2.dcm", "d/3.dcm"]),
    (
        "mrxs",
        "s.mrxs",
        &[
            "s.mrxs",
            "s/Slidedat.ini",
            "s/Index.dat",
            "s/Data0000.dat",
            "s/Data0001.dat",
        ],
    ),
    (
        "vsi",
        "s.vsi",
        &[
            "s.vsi",
            "_s_/stack1/frame_t.ets",
            "_s_/stack10001/frame_t.ets",
        ],
    ),
    ("dicom", "s.dcm", &["s.dcm"]),
    (
        "vms",
        "s.vms",
        &[
            "s.vms",
            "s.jpg",
            "s(1,0).jpg",
            "s_map.jpg",
            "s_macro.jpg",
            "s.opt",
        ],
    ),
    ("vmu", "s.vmu", &["s.vmu", "i.ngr", "m.ngr", "macro.jpg"]),
    ("isyntax", "s.isyntax", &["s.isyntax"]),
    ("czi", "s.czi", &["s.czi"]),
    ("kfb", "s.kfb", &["s.kfb"]),
    ("ndpi", "s.ndpi", &["s.ndpi"]),
    ("trestle", "s.tif", &["s.tif", "s.Full"]),
    ("leica", "s.scn", &["s.scn"]),
    ("aperio", "s.svs", &["s.svs"]),
    ("huron", "s.tif", &["s.tif"]),
    ("bif", "s.bif", &["s.bif"]),
    ("philips", "s.tiff", &["s.tiff"]),
    ("argos", "s.avs", &["s.avs"]),
    ("ome-tiff", "s.ome.tiff", &["s.ome.tiff"]),
    ("generic-tiff", "s.tif", &["s.tif"]),
];

/// The engine the driver targets read on: low limits, so that a real over-allocation fails
/// fast, small caches, two decode threads.
///
/// # Panics
///
/// When the engine cannot start its threads.
#[must_use]
pub fn engine() -> Engine {
    let mut limits = Limits::DEFAULT;
    limits.read_bytes = ByteSize::mib(16);
    limits.tile_bytes = ByteSize::mib(16);
    limits.image_bytes = ByteSize::mib(16);
    limits.decode_pixels = 1 << 24;
    limits.j2k_decoder_bytes = ByteSize::mib(64);
    limits.tag_bytes = ByteSize::mib(4);
    limits.tile_table_bytes = ByteSize::mib(16);
    limits.planned_tiles = 1 << 14;
    Engine::builder()
        .tile_cache(32 << 20)
        .metadata_cache(8 << 20)
        .threads(2)
        .limits(limits)
        .build()
        .expect("the fuzz engine")
}

/// The files of a slide: (path, bytes).
pub type Files = Vec<(&'static str, Vec<u8>)>;

/// The path opened and the files of `target`'s slide in `data`; `None` for an unknown target.
pub fn files(target: &str, data: &[u8]) -> Option<(&'static str, Files)> {
    let &(_, open, names) = DRIVER_TARGETS.iter().find(|t| t.0 == target)?;
    let mut rest = data;
    let mut out = Vec::with_capacity(names.len());
    for (k, &name) in names.iter().enumerate() {
        let bytes = match rest.split_first_chunk::<4>() {
            Some((len, after)) if k + 1 < names.len() => {
                let len = usize::try_from(u32::from_le_bytes(*len))
                    .unwrap_or(usize::MAX)
                    .min(after.len());
                let (b, r) = after.split_at(len);
                rest = r;
                b
            }
            _ => std::mem::take(&mut rest),
        };
        out.push((name, bytes.to_vec()));
    }
    Some((open, out))
}

/// Opens `data` as a slide of `target` (one of [`DRIVER_TARGETS`]) with that driver only, on
/// `engine`, and reads it as a viewer does: metadata, a few small regions of every level, the
/// data regions, the associated images, the ICC profile, and the first tile.
/// True when the driver opened the slide.
///
/// # Panics
///
/// On an unknown target, and on an error of kind [`ErrorKind::Internal`]: a panic inside the
/// library, caught there, is still a bug.
pub fn open_and_read(engine: &Engine, target: &str, data: &[u8]) -> bool {
    let (_, files) = files(target, data).unwrap_or_else(|| panic!("no fuzz target {target}"));
    let mut dir = MemDir::new();
    for (name, bytes) in files {
        let blob: Arc<MemBlob> = Arc::new(MemBlob::new(bytes));
        dir.insert(name, blob).expect("a fuzz file name");
    }
    let Some(slide) = ok(open(engine, target, Arc::new(dir))) else {
        return false;
    };
    exercise(&slide);
    true
}

/// The slide of `target` in `dir`, opened by that target's driver only.
///
/// # Errors
///
/// What the driver reports.
///
/// # Panics
///
/// On an unknown target.
pub fn open(engine: &Engine, target: &str, dir: Arc<dyn Dir>) -> Result<Slide> {
    let (driver, path) = fuzz_driver(target)
        .zip(DRIVER_TARGETS.iter().find(|t| t.0 == target).map(|t| t.1))
        .unwrap_or_else(|| panic!("no fuzz target {target}"));
    block_on(engine.open_by(Location::Dir(dir, path.to_string()), &[driver]))
}

/// `r`'s value; `None` for an error, a panic for an internal one.
fn ok<T>(r: Result<T>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) if e.kind() == ErrorKind::Internal => panic!("internal error: {e}"),
        Err(_) => None,
    }
}

/// What a viewer reads, every error checked by `ok`.
pub fn exercise(s: &Slide) {
    let _ = (s.info().mpp, s.properties().len(), s.images().len());
    ok(s.icc_profile());
    for (i, l) in s.levels().iter().enumerate().take(12) {
        let w = i64::try_from(l.width).unwrap_or(i64::MAX);
        let h = i64::try_from(l.height).unwrap_or(i64::MAX);
        for (x, y) in [(0, 0), (w / 3, h / 3), (w - 100, h - 60), (-50, -50)] {
            ok(s.read(crate::ReadRequest::at_level(i, x, y, 256, 192)));
        }
        ok(s.read(crate::ReadRequest::at_level(i, 0, 0, 64, 64).with_format(PixelFormat::Rgba8)));
        ok(s.data_regions(i));
    }
    let _ = s.best_level(4.0);
    for a in s.associated().iter().take(8) {
        ok(s.read_associated(&a.name));
    }
    // the first stored chunk, read whole: the path of a viewer that reads tile by tile
    if let Some(r) = s.tiles(0).and_then(|g| g.rect(0, 0)) {
        let side = |n: u64| u32::try_from(n.min(1024)).unwrap_or(1024);
        ok(s.read(crate::ReadRequest::at_level(
            0,
            r.x,
            r.y,
            side(r.width),
            side(r.height),
        )));
    }
}

/// Writes this format's fuzz seed to `$LAMELLE_FUZZ_SEEDS/{target}/{name}` (run by hand with
/// `--ignored` when the builder changes; the seeds are committed in `fuzz/seeds/`).
#[cfg(test)]
pub(crate) fn write_fuzz_seed(target: &str, name: &str, bytes: &[u8]) {
    let Some(root) = std::env::var_os("LAMELLE_FUZZ_SEEDS") else {
        return;
    };
    let dir = std::path::Path::new(&root).join(target);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(bytes.len() <= 64 << 10, "a seed of {} bytes", bytes.len());
    std::fs::write(dir.join(name), bytes).unwrap();
}

/// `files` (path, bytes) as an input of `target`: its files in its order, each but the last
/// behind its length; a file `target` names that `files` lacks is empty.
#[cfg(test)]
pub(crate) fn bundle_input(target: &str, files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let &(_, _, names) = DRIVER_TARGETS.iter().find(|t| t.0 == target).unwrap();
    let mut input = Vec::new();
    for (k, want) in names.iter().enumerate() {
        let bytes = files
            .iter()
            .find(|(p, _)| p == want)
            .map_or(&[][..], |f| &f.1[..]);
        if k + 1 < names.len() {
            input.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
        }
        input.extend_from_slice(bytes);
    }
    input
}

/// The XML of the formats' metadata, through the nesting check, with and without DTDs (bit 0
/// of the first byte).
pub fn xml(data: &[u8]) {
    let mut i = Input(data);
    let opts = ParsingOptions {
        allow_dtd: i.byte() & 1 == 1,
        ..ParsingOptions::default()
    };
    if let Ok(s) = std::str::from_utf8(i.0) {
        ok(parse_xml(s, "fuzz", MAX_XML_NESTING, opts).map(drop));
    }
}

/// The fuzzer's bytes: modes and sizes from the front, the stream after them.
struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn byte(&mut self) -> u8 {
        let (b, rest) = self.0.split_first().map_or((0, &[][..]), |(b, r)| (*b, r));
        self.0 = rest;
        b
    }

    /// A size of 1 to `max`.
    fn size(&mut self, max: u32) -> u32 {
        let v = u32::from(u16::from_le_bytes([self.byte(), self.byte()]));
        1 + v % max
    }
}

/// JPEG: whole streams in every colour coding, with shared tables split from the front (as
/// TIFF's JPEGTables), at 1/2 to 1/8 scale, and of 2 to 16 bits (DICOM lossless, 12-bit).
/// Bit 7 of the mode byte is not read (it once picked the decoder).
pub fn jpeg(data: &[u8]) {
    let mut i = Input(data);
    let mode = i.byte();
    let coding = [JpegColor::Auto, JpegColor::Rgb, JpegColor::YCbCr][usize::from(mode % 3)];
    match mode / 3 % 4 {
        0 => fuzz::jpeg(i.0, None, coding),
        1 => {
            let n = (usize::from(i.byte()) * 4).min(i.0.len());
            let (tables, stream) = i.0.split_at(n);
            fuzz::jpeg(stream, Some(tables), coding)
        }
        2 => fuzz::jpeg_scaled(i.0, 1 << (1 + u32::from(mode) % 3)),
        _ => {
            let stored = 2 + u32::from(i.byte()) % 15;
            fuzz::jpeg_deep(i.0, coding, stored)
        }
    }
}

/// JPEG 2000: codestreams and JP2 files, with and without the YCbCr transform (bit 0 of the
/// mode byte), whole or at 1/2 to 1/8 of the resolution (bits 2-3, wavelet levels skipped). Bit
/// 1 is not read (it once picked the decoder).
pub fn j2k(data: &[u8]) {
    let mut i = Input(data);
    let mode = i.byte();
    let (ycbcr, shift) = (mode & 1 == 1, u32::from(mode >> 2 & 3));
    fuzz::j2k(i.0, ycbcr, shift);
}

/// JPEG XR as CZI stores it: the expected size and sample width from the front.
pub fn jpegxr(data: &[u8]) {
    let mut i = Input(data);
    let wide = i.byte() & 1 == 1;
    let (w, h) = (i.size(2048), i.size(2048));
    fuzz::jpegxr(i.0, w, h, wide);
}

/// The TIFF sample codecs (LZW, deflate, PackBits, Zstandard, raw) into RGB, with every
/// sample layout: the compression, size and layout from the front.
pub fn tiff_samples(data: &[u8]) {
    let mut i = Input(data);
    let compression =
        fuzz::SAMPLE_COMPRESSIONS[usize::from(i.byte()) % fuzz::SAMPLE_COMPRESSIONS.len()];
    let (w, h) = (i.size(1024), i.size(1024));
    let layout = i.byte();
    let sub = [1, 2, 4];
    let per_pixel = 1 + u16::from(layout % 5);
    let bits = if layout & 0x08 == 0 { 8 } else { 16 };
    let predictor = 1 + u16::from(layout >> 4 & 1);
    let photometric = [0, 1, 2, 6, 3][usize::from(layout >> 5) % 5];
    let subsampling = [
        sub[usize::from(i.byte()) % 3],
        sub[usize::from(i.byte()) % 3],
    ];
    let big_endian = layout & 0x80 != 0;
    fuzz::tiff_samples(
        compression,
        i.0,
        (w, h),
        (per_pixel, bits, predictor, photometric),
        subsampling,
        big_endian,
    );
}

/// DICOM RLE Lossless frames of a size from the front.
pub fn dicom_rle(data: &[u8]) {
    let mut i = Input(data);
    let (w, h) = (i.size(2048), i.size(2048));
    fuzz::dicom_rle(i.0, w, h);
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[test]
    fn bytes_from_the_front_then_zeros() {
        let mut i = Input(&[7, 8]);
        assert_eq!((i.byte(), i.byte(), i.byte(), i.byte()), (7, 8, 0, 0));
        assert!(i.0.is_empty());
    }

    /// Sizes: a little-endian u16 from the front, 1 to `max`.
    #[rstest]
    #[case::empty(&[], 2048, 1, 0)]
    #[case::one_byte(&[5], 2048, 6, 0)]
    #[case::low_high(&[0x01, 0x02, 9], 2048, 0x0202, 1)]
    #[case::max_u16(&[0xff, 0xff], 2048, 2048, 0)]
    #[case::wraps_to_one(&[0x00, 0x08], 2048, 1, 0)]
    #[case::largest(&[0xff, 0x07], 2048, 2048, 0)]
    #[case::max_one(&[0xff, 0xff], 1, 1, 0)]
    fn sizes(#[case] b: &[u8], #[case] max: u32, #[case] want: u32, #[case] left: usize) {
        let mut i = Input(b);
        assert_eq!(i.size(max), want);
        assert_eq!(i.0.len(), left);
    }

    /// Every entry point with no input, one byte, and every first byte: an error, never a panic.
    #[rstest]
    fn entry_points_take_any_mode_byte(
        #[values(jpeg, j2k, jpegxr, tiff_samples, dicom_rle, xml)] target: fn(&[u8]),
    ) {
        target(&[]);
        for mode in 0..=255u8 {
            target(&[mode]);
            target(&[mode, 0xff, 0xd8, 0xff, 0, 0, 0, 0, 0]);
        }
    }

    /// The seeds and regressions of the codec targets (`fuzz/seeds/<target>/`,
    /// `fuzz/regressions/<target>/`): decoded or refused, never a panic, and never a decoded
    /// image that does not fill its size.
    #[test]
    fn seeds_and_regressions_replay() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
        type Target = (&'static str, fn(&[u8]));
        let targets: [Target; 5] = [
            ("jpeg", jpeg),
            ("j2k", j2k),
            ("jpegxr", jpegxr),
            ("tiff_samples", tiff_samples),
            ("dicom_rle", dicom_rle),
        ];
        let mut n = 0;
        for (dir, target) in targets {
            for kind in ["seeds", "regressions"] {
                let Ok(files) = std::fs::read_dir(root.join(kind).join(dir)) else {
                    continue;
                };
                for f in files {
                    target(&std::fs::read(f.unwrap().path()).unwrap());
                    n += 1;
                }
            }
        }
        assert!(n >= 20, "{n} inputs");
    }

    /// Every driver of the registry has a target, and every target a driver.
    #[test]
    fn every_driver_has_a_target() {
        use crate::formats::drivers;
        let mut reached: Vec<_> = DRIVER_TARGETS
            .iter()
            .map(|t| fuzz_driver(t.0).unwrap_or_else(|| panic!("{}", t.0)))
            .map(|d| (d.name(), d.container()))
            .collect();
        reached.sort_unstable_by_key(|r| r.0);
        reached.dedup();
        let mut all: Vec<_> = drivers()
            .iter()
            .map(|d| (d.name(), d.container()))
            .collect();
        all.sort_unstable_by_key(|r| r.0);
        all.dedup();
        assert_eq!(reached, all);
        // the two DICOM drivers share a name: both are reached
        assert_eq!(
            DRIVER_TARGETS.len(),
            drivers().len() + 1,
            "vmu is the one extra"
        );
    }

    /// A slide of several files: lengths from the front, the last file takes the rest, a
    /// length past the end takes what is there.
    #[rstest]
    #[case::one_file("dicom", &[1, 2, 3], vec![vec![1, 2, 3]])]
    #[case::split(
        "vmu",
        &[1, 0, 0, 0, 9, 2, 0, 0, 0, 7, 8, 0, 0, 0, 0, 5, 6],
        vec![vec![9], vec![7, 8], vec![], vec![5, 6]],
    )]
    #[case::short("vmu", &[9, 0, 0, 0, 1, 2], vec![vec![1, 2], vec![], vec![], vec![]])]
    #[case::no_length("vmu", &[1, 2], vec![vec![1, 2], vec![], vec![], vec![]])]
    fn files_of_a_bundle(#[case] target: &str, #[case] data: &[u8], #[case] want: Vec<Vec<u8>>) {
        let (_, got) = files(target, data).unwrap();
        let got: Vec<Vec<u8>> = got.into_iter().map(|f| f.1).collect();
        assert_eq!(got, want);
    }

    /// The slide and bundle seeds and regressions (`fuzz/seeds/{slide,bundle}/`,
    /// `fuzz/regressions/{slide,bundle}/`, the inputs of the first `slide` and `bundle`
    /// targets), through every driver target they fit: opened or refused, never a panic or an
    /// internal error. Bundles start with their kind (the first `bundle` target's order).
    #[test]
    fn slide_seeds_and_regressions_replay() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz");
        let engine = engine();
        let single: Vec<&str> = DRIVER_TARGETS
            .iter()
            .filter(|t| t.2.len() == 1)
            .map(|t| t.0)
            .collect();
        let bundles = ["mrxs", "vms", "vmu", "vsi", "dicom-series"];
        let (mut n, mut opened) = (0, 0);
        for kind in ["seeds", "regressions"] {
            for (dir, is_bundle) in [("slide", false), ("bundle", true)] {
                let Ok(found) = std::fs::read_dir(root.join(kind).join(dir)) else {
                    continue;
                };
                for f in found {
                    let data = std::fs::read(f.unwrap().path()).unwrap();
                    if is_bundle {
                        let Some((k, rest)) = data.split_first() else {
                            continue;
                        };
                        let target = bundles[usize::from(*k) % bundles.len()];
                        opened += usize::from(open_and_read(&engine, target, rest));
                    } else {
                        for target in &single {
                            opened += usize::from(open_and_read(&engine, target, &data));
                        }
                        // trestle's slide is two files: the seed, then no macro
                        let len = u32::try_from(data.len()).unwrap().to_le_bytes();
                        let two = [&len[..], &data].concat();
                        opened += usize::from(open_and_read(&engine, "trestle", &two));
                    }
                    n += 1;
                }
            }
        }
        assert!(n >= 10, "{n} inputs");
        // the seeds are slides: most open, and their reads ran
        assert!(opened >= n / 2, "{opened} of {n} inputs opened");
    }

    /// Every driver target's seeds, in its own input layout, under `$LAMELLE_FUZZ_SEEDS`: the
    /// synthetic slides of the golden corpus routed by format, the test kit's bundle seeds
    /// without their kind byte. NDPI, BIF and iSyntax seeds come from their drivers' tests.
    #[test]
    #[ignore = "writes the fuzz seeds: LAMELLE_FUZZ_SEEDS=<dir>"]
    fn write_seeds() {
        use lamelle_testkit::tiff::{W, px, with};

        let route = |name: &'static str| -> Option<&'static str> {
            Some(match name {
                n if n.contains("aperio") => "aperio",
                n if n.contains("argos") => "argos",
                n if n.contains("huron") => "huron",
                n if n.contains("ome") => "ome-tiff",
                n if n.contains("philips") => "philips",
                n if n.contains("trestle") => "trestle",
                n if n.contains("leica") => "leica",
                n if n.contains("zeiss") || n.starts_with("czi") => "czi",
                "dicom-series" | "seed-bundle-dicom" => "dicom-series",
                // the test kit's MRXS, VMS and VSI seeds do not open (their slides lack
                // a key): the drivers' tests write the seeds of these targets
                "seed-bundle-mrxs" | "seed-bundle-vms" | "seed-bundle-vsi" => return None,
                n if n.starts_with("seed-bundle-") => &n["seed-bundle-".len()..],
                n if n.starts_with("dicom") || n == "seed-dicom" => "dicom",
                n if n.starts_with("vmu") => "vmu",
                n if n.contains("generic") || n.starts_with("tiff") || n.contains("strip") => {
                    "generic-tiff"
                }
                _ => return None,
            })
        };
        let mut n = 0;
        for slide in lamelle_testkit::corpus::synthetic() {
            let Some(target) = route(slide.name) else {
                continue;
            };
            let &(_, _, names) = DRIVER_TARGETS.iter().find(|t| t.0 == target).unwrap();
            // the target's files in its order, each but the last behind its length; a file
            // named otherwise in the corpus goes by position
            let mut input = Vec::new();
            for (k, want) in names.iter().enumerate() {
                let bytes = match names.len() {
                    1 => slide.files[0].1.clone(),
                    _ => slide
                        .files
                        .iter()
                        .find(|(p, _)| p == want)
                        .or_else(|| slide.files.get(k))
                        .map(|f| f.1.clone())
                        .unwrap_or_default(),
                };
                if k + 1 < names.len() {
                    input.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
                }
                input.extend_from_slice(&bytes);
            }
            if input.len() <= 64 << 10 {
                write_fuzz_seed(target, slide.name, &input);
                n += 1;
            }
        }
        // Huron, ARGOS and OME-TIFF: the corpus's slides of these vendors pass 64 KiB; a
        // small pyramid with the same vendor tags
        let ome = r#"<?xml version="1.0" encoding="UTF-8"?><OME xmlns="http://www.openmicroscopy.org/Schemas/OME/2016-06" UUID="urn:uuid:1"><Image ID="Image:0" Name="slide"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="64" SizeY="48" SizeC="3" SizeZ="1" SizeT="1"><Channel ID="Channel:0:0" SamplesPerPixel="3"/><TiffData IFD="0" PlaneCount="1"/></Pixels></Image></OME>"#;
        for (target, tag, text) in [
            ("huron", 271, "Huron Digital Pathology"),
            (
                "argos",
                65000,
                "<Argos.Scan.Metadata><MinZ>0</MinZ><MaxZ>0</MaxZ></Argos.Scan.Metadata>",
            ),
            ("ome-tiff", 270, ome),
        ] {
            let mut w = W::classic();
            let e0 = with(w.rgb_tiled(64, 48, 16, px), w.ascii(tag, text));
            let e1 = w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y));
            let d = [w.ifd(&e0), w.ifd(&e1)];
            w.chain(&d);
            write_fuzz_seed(target, "small-pyramid.tif", &w.finish());
            n += 1;
        }
        assert!(n > 0 || std::env::var_os("LAMELLE_FUZZ_SEEDS").is_none());
    }

    /// Each driver target has seeds of its own format in its own layout
    /// (`crates/lamelle-core/fuzz/seeds/<target>/`, the CI fuzz job's seeds), and at least one
    /// of them opens with that driver: the fuzzer starts past the probe.
    #[test]
    fn every_target_has_a_seed_that_opens() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
        let engine = engine();
        for &(target, _, _) in DRIVER_TARGETS {
            let files = std::fs::read_dir(root.join(target))
                .unwrap_or_else(|e| panic!("no seeds for {target}: {e}"));
            let opened = files
                .map(|f| std::fs::read(f.unwrap().path()).unwrap())
                .filter(|data| open_and_read(&engine, target, data))
                .count();
            assert!(opened > 0, "no seed of {target} opens");
        }
    }
}
