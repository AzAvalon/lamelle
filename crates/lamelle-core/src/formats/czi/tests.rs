//! The CZI driver: its cases and damaged slides (through [`Slide`], a thin adapter with
//! per-call methods), hostile files, I/O faults at open, and slides read against the golden
//! tables, from files, an in-memory directory and a store.

use crate::formats::stored::Stored;
use std::{
    future::ready,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use lamelle_testkit::slides::{CziBlock, MACRO_JPEG, TempDir, czi_bytes, czi_xml};
use rstest::rstest;

use crate::{
    ByteSize, Error, ErrorKind, Level, Location, OpenOptions,
    api::Engine,
    core::{
        error::{Limit, Result, StorageClass, StorageError},
        geom::Region,
        io::{Access, Blob, BoxFut, MemBlob, MemDir, Version},
        limits::Limits,
        source::Container,
    },
};

/// An image as the adapter returns it.
#[derive(Debug)]
struct Image {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

/// A slide with per-call methods.
struct Slide(crate::api::Slide);

impl Slide {
    fn open(p: &Path) -> Result<Slide> {
        engine().open(p).map(Slide)
    }

    fn container(&self) -> Container {
        self.0.info().container
    }

    fn levels(&self) -> &[Level] {
        self.0.levels()
    }

    fn dimensions(&self) -> (u64, u64) {
        let l = &self.0.levels()[0];
        (l.width, l.height)
    }

    fn properties(&self) -> &std::collections::BTreeMap<String, String> {
        self.0.properties()
    }

    fn read_region(&self, l: usize, x: i64, y: i64, w: u32, h: u32) -> Result<Image> {
        let i = self.0.read(crate::ReadRequest::at_level(l, x, y, w, h))?;
        Ok(Image {
            width: i.width(),
            height: i.height(),
            data: i.as_bytes().to_vec(),
        })
    }

    fn data_regions(&self, l: usize) -> Result<Vec<Region>> {
        self.0.data_regions(l)
    }

    fn associated_images(&self) -> Vec<String> {
        self.0.associated().iter().map(|a| a.name.clone()).collect()
    }

    fn read_associated_image(&self, name: &str) -> Result<Image> {
        let i = self.0.read_associated(name)?;
        Ok(Image {
            width: i.width(),
            height: i.height(),
            data: i.as_bytes().to_vec(),
        })
    }
}

/// An engine of two decode threads.
fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// The error under the [`Error::Shared`] of a read.
fn unshared(e: &Error) -> &Error {
    match e {
        Error::Shared(inner) => unshared(inner),
        e => e,
    }
}

/// `bytes` opened as a blob of the caller's, on an engine of its own, under `limits`.
fn open_bytes(bytes: Vec<u8>, limits: Limits) -> Result<crate::api::Slide> {
    let blob: Arc<dyn Blob> = Arc::new(MemBlob::new(bytes));
    engine().open_with(
        Location::Blob(blob),
        OpenOptions::default().with_limits(limits),
    )
}

// --- CZI cases ---

fn write(name: &str, bytes: Vec<u8>) -> (PathBuf, TempDir) {
    let dir = TempDir::new(&format!("czi-{name}"));
    let p = dir.0.join("slide.czi");
    std::fs::write(&p, bytes).unwrap();
    (p, dir)
}

/// A `w` x `h` BGR24 subblock of one colour (given as RGB), uncompressed.
fn block(
    x: i32,
    y: i32,
    (w, h): (u32, u32),
    ds: u32,
    scene: i32,
    m: Option<i32>,
    rgb: [u8; 3],
) -> CziBlock {
    let data = [rgb[2], rgb[1], rgb[0]].repeat((w * h) as usize);
    CziBlock {
        pixel_type: 3,
        compression: 0,
        x,
        y,
        w,
        h,
        ds,
        scene: Some(scene),
        m,
        data,
    }
}

const RED: [u8; 3] = [200, 0, 0];
const GREEN: [u8; 3] = [0, 200, 0];
const BLUE: [u8; 3] = [0, 0, 200];
const GREY: [u8; 3] = [90, 90, 90];
const WHITE: [u8; 3] = [255, 255, 255];

/// Two scenes in one coordinate space starting at (-1000, 500): scene 0 is two camera tiles
/// overlapping by 8 columns (mosaic indices 1 then 0), scene 1 one tile 60 pixels to the right;
/// a level of downsample 2 per scene (scene 1's at an odd level-0 x), and a level of
/// downsample 4 for scene 0 only (dropped: scene 1 would be missing from it).
fn two_scenes() -> Vec<u8> {
    let blocks = [
        block(-1000, 500, (24, 16), 1, 0, Some(1), RED),
        block(-984, 500, (24, 16), 1, 0, Some(0), GREEN),
        block(-900, 502, (20, 14), 1, 1, Some(0), BLUE),
        block(-1000, 500, (20, 8), 2, 0, None, GREY),
        block(-899, 502, (10, 7), 2, 1, None, GREY),
        block(-1000, 500, (10, 4), 4, 0, None, GREY),
    ];
    czi_bytes(&blocks, &czi_xml(120, 16, Some(2)), &[])
}

#[test]
fn scenes_levels_and_overlaps() {
    let (p, d) = write("scenes", two_scenes());
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.container(), Container::Czi);
    // an in-memory directory reads as the file (and the store and the recorded answers
    // too)
    same_as_recorded(&p, &d, "slide.czi");
    let sizes: Vec<_> = s
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample))
        .collect();
    assert_eq!(sizes, [(120, 16, 1.0), (60, 8, 2.0)]);
    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "zeiss");
    assert_eq!(props["openslide.mpp-x"], "0.25");
    for (k, v) in [("x", "0"), ("y", "0"), ("width", "40"), ("height", "16")] {
        assert_eq!(props[&format!("openslide.region[0].{k}")], v);
    }
    for (k, v) in [("x", "100"), ("y", "2"), ("width", "20"), ("height", "14")] {
        assert_eq!(props[&format!("openslide.region[1].{k}")], v);
    }

    let img = s.read_region(0, 0, 0, 120, 16).unwrap();
    let px = |x: usize, y: usize| <[u8; 3]>::try_from(&img.data[(y * 120 + x) * 3..][..3]).unwrap();
    // the overlap (columns 16 to 23) shows mosaic index 1, the first tile
    assert_eq!(px(0, 0), RED);
    assert_eq!(px(16, 5), RED);
    assert_eq!(px(23, 15), RED);
    assert_eq!(px(24, 15), GREEN);
    assert_eq!(px(39, 0), GREEN);
    // between the scenes and around scene 1: background
    assert_eq!(px(40, 0), WHITE);
    assert_eq!(px(100, 1), WHITE);
    assert_eq!(px(100, 2), BLUE);
    assert_eq!(px(119, 15), BLUE);

    // level 1: scene 1 starts at level-0 x 101, level x 50.5, placed at 51
    let img = s.read_region(1, 0, 0, 60, 8).unwrap();
    let px = |x: usize, y: usize| <[u8; 3]>::try_from(&img.data[(y * 60 + x) * 3..][..3]).unwrap();
    assert_eq!(px(19, 7), GREY);
    assert_eq!(px(20, 0), WHITE);
    assert_eq!(px(50, 1), WHITE);
    assert_eq!(px(51, 1), GREY);
    assert_eq!(px(59, 7), GREY);

    // the scenes are the data regions
    assert_eq!(
        s.data_regions(0).unwrap(),
        [
            Region {
                x: 0,
                y: 0,
                width: 40,
                height: 16
            },
            Region {
                x: 100,
                y: 2,
                width: 20,
                height: 14
            }
        ]
    );
}

/// 4 x 2 BGR48 pixels (B = 0x10ii, G = 0x20ii, R = 0x30ii), little endian.
fn bgr48_le() -> Vec<u8> {
    let mut le = Vec::new();
    for i in 0..8u8 {
        for hi in [0x10u8, 0x20, 0x30] {
            le.extend_from_slice(&[i, hi + i]);
        }
    }
    le
}

/// The stored data of the 4 x 2 test subblock in each pixel type and codec.
fn codec_data(pixel_type: i32, compression: i32) -> Vec<u8> {
    let le = bgr48_le();
    match (pixel_type, compression) {
        (4, 0) => le,
        (4, 5) => zstd::bulk::compress(&le, 3).unwrap(),
        (4, 6) => {
            // zstd v1 with HiLo byte packing: all low bytes, then all high bytes
            let lo: Vec<u8> = le.iter().step_by(2).copied().collect();
            let hi: Vec<u8> = le.iter().skip(1).step_by(2).copied().collect();
            let mut hilo = vec![3u8, 1, 1];
            hilo.extend_from_slice(&zstd::bulk::compress(&[lo, hi].concat(), 3).unwrap());
            hilo
        }
        (3, 5) => {
            let rgb24: Vec<u8> = (0..8u8).flat_map(|i| [i, 2 * i, 3 * i]).collect();
            zstd::bulk::compress(&rgb24, 3).unwrap()
        }
        _ => unreachable!(),
    }
}

/// The 4 x 2 test subblock of `pt` and `comp` alone in a slide.
fn codec_slide(pt: i32, comp: i32) -> Vec<u8> {
    let b = CziBlock {
        pixel_type: pt,
        compression: comp,
        x: 0,
        y: 0,
        w: 4,
        h: 2,
        ds: 1,
        scene: None,
        m: None,
        data: codec_data(pt, comp),
    };
    czi_bytes(&[b], &czi_xml(4, 2, None), &[])
}

#[rstest]
#[case::bgr48_raw(4, 0)]
#[case::bgr48_zstd0(4, 5)]
#[case::bgr48_zstd1_hilo(4, 6)]
#[case::bgr24_zstd0(3, 5)]
fn zstd_and_48_bit_samples(#[case] pt: i32, #[case] comp: i32) {
    let (p, _d) = write(&format!("codec-{pt}-{comp}"), codec_slide(pt, comp));
    let img = Slide::open(&p).unwrap().read_region(0, 0, 0, 4, 2).unwrap();
    let want: Vec<u8> = if pt == 4 {
        (0..8u8)
            .flat_map(|i| [0x30 + i, 0x20 + i, 0x10 + i])
            .collect()
    } else {
        (0..8u8).flat_map(|i| [3 * i, 2 * i, i]).collect()
    };
    assert_eq!(img.data, want, "pixel type {pt}, compression {comp}");
}

#[test]
fn associated_images() {
    let label = czi_bytes(
        &[block(0, 0, (3, 2), 1, 0, None, GREEN)],
        &czi_xml(3, 2, None),
        &[],
    );
    let gray = CziBlock {
        pixel_type: 0,
        ..block(0, 0, (3, 2), 1, 0, None, GREEN)
    };
    let gray_preview = czi_bytes(&[gray], &czi_xml(3, 2, None), &[]);
    let bytes = czi_bytes(
        &[block(0, 0, (8, 8), 1, 0, None, RED)],
        &czi_xml(8, 8, Some(1)),
        &[
            ("Label", "CZI", label),
            // a pixel type lamelle does not read: left out, the slide opens
            ("SlidePreview", "CZI", gray_preview),
            ("Other", "CZI", Vec::new()),
        ],
    );
    let (p, _d) = write("assoc", bytes);
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.associated_images(), ["label"]);
    let l = s.read_associated_image("label").unwrap();
    assert_eq!((l.width, l.height), (3, 2));
    assert_eq!(l.data, GREEN.repeat(6));
    assert!(matches!(
        s.read_associated_image("macro"),
        Err(Error::NoAssociatedImage(_))
    ));
}

/// The first attachment of a name is the one read, the others are not looked at: a directory
/// may list one thousands of times.
#[test]
fn repeated_attachments_are_read_once() {
    let image = |color, w| {
        czi_bytes(
            &[block(0, 0, (w, 2), 1, 0, None, color)],
            &czi_xml(w, 2, None),
            &[],
        )
    };
    let bytes = |repeats: usize| {
        let mut atts = vec![("Label", "CZI", image(GREEN, 3))];
        atts.extend((0..repeats).map(|_| ("Label", "CZI", image(RED, 5))));
        czi_bytes(
            &[block(0, 0, (8, 8), 1, 0, None, RED)],
            &czi_xml(8, 8, Some(1)),
            &atts,
        )
    };
    let s = open_bytes(bytes(1), Limits::DEFAULT).unwrap();
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["label"]);
    assert_eq!(
        s.read_associated("label").unwrap().as_bytes(),
        GREEN.repeat(6)
    );
    // each repeat read would take three reads of the open
    let limits = Limits {
        open_requests: 32,
        ..Limits::DEFAULT
    };
    open_bytes(bytes(100), limits).unwrap();
}

/// Opening refuses what lamelle does not read (unsupported) and what cannot be right (corrupt).
#[rstest]
// 8-bit grey
#[case::grey(CziBlock { pixel_type: 0, ..block(0, 0, (4, 4), 1, 0, None, RED) }, czi_xml(4, 4, None), "unsupported")]
// a subblock of a scene the metadata does not have
#[case::scene_not_in_metadata(block(0, 0, (4, 4), 1, 1, None, RED), czi_xml(4, 4, Some(1)), "corrupt")]
// no size in the metadata
#[case::no_image_size(block(0, 0, (4, 4), 1, 0, None, RED), "<ImageDocument/>".into(), "corrupt")]
fn refused(#[case] b: CziBlock, #[case] xml: String, #[case] kind: &str) {
    let (p, _d) = write("refused", czi_bytes(&[b], &xml, &[]));
    match Slide::open(&p).err() {
        Some(Error::Unsupported { .. }) => assert_eq!(kind, "unsupported"),
        Some(Error::Corrupt(_)) => assert_eq!(kind, "corrupt"),
        Some(e) => panic!("{e}"),
        None => panic!("opened"),
    }
}

/// Subblocks that open but fail when read: a damaged JPEG XR stream (a decode error), data
/// shorter than its pixels.
#[rstest]
#[case::damaged_jpeg_xr(CziBlock { compression: 4, ..block(0, 0, (4, 4), 1, 0, None, RED) }, "JpegXr")]
#[case::short_data(CziBlock { data: vec![0; 10], ..block(0, 0, (4, 4), 1, 0, None, RED) }, "corrupt file: CZI: 10 bytes for a 4x4 subblock")]
fn subblocks_failing_when_read(#[case] b: CziBlock, #[case] what: &str) {
    let (p, _d) = write("readfail", czi_bytes(&[b], &czi_xml(4, 4, None), &[]));
    let e = Slide::open(&p)
        .unwrap()
        .read_region(0, 0, 0, 4, 4)
        .unwrap_err();
    // decode errors: the codec named (its message depends on the codec build)
    match unshared(&e) {
        Error::Decode { codec, .. } => assert_eq!(format!("{codec:?}"), what),
        e => assert_eq!(e.to_string(), what),
    }
}

#[cfg(feature = "object-store")]
#[test]
fn object_store_reads_like_a_file() {
    let (p, d) = write("store", two_scenes());
    let a = Slide::open(&p).unwrap();
    let e = engine();
    let b = Slide(e.open(in_store(&e, &d, "slide.czi")).unwrap());
    assert_eq!(a.levels(), b.levels());
    assert_eq!(a.properties(), b.properties());
    for level in 0..a.levels().len() {
        let ra = a.read_region(level, 0, 0, 60, 16).unwrap();
        let rb = b.read_region(level, 0, 0, 60, 16).unwrap();
        assert_eq!(ra.data, rb.data, "level {level}");
    }
}

// ---- container edges: offsets, counts and sizes read from the file ----

fn u64_at(f: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(f[o..o + 8].try_into().unwrap())
}

fn set_u64(f: &mut [u8], o: usize, v: u64) {
    f[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

fn set_i32(f: &mut [u8], o: usize, v: i32) {
    f[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// Where the file header keeps the directory, metadata and attachment directory positions.
const DIRECTORY: usize = 84;
const METADATA: usize = 92;
const ATTACHMENTS: usize = 104;

/// Entry `i` of the subblock directory (entries of three dimensions: X, Y, C).
fn entry_at(f: &[u8], i: usize) -> usize {
    u64_at(f, DIRECTORY) as usize + 32 + 128 + (32 + 3 * 20) * i
}

/// Four 4 x 4 subblocks of an 8 x 8 image (red, green, blue, grey in reading order), without
/// scene or mosaic index; `with(i, block)` changes block `i`.
fn quad(with: impl Fn(usize, CziBlock) -> CziBlock) -> Vec<CziBlock> {
    [(0, 0, RED), (4, 0, GREEN), (0, 4, BLUE), (4, 4, GREY)]
        .into_iter()
        .enumerate()
        .map(|(i, (x, y, c))| {
            with(
                i,
                CziBlock {
                    scene: None,
                    ..block(x, y, (4, 4), 1, 0, None, c)
                },
            )
        })
        .collect()
}

fn quad_bytes() -> Vec<u8> {
    czi_bytes(&quad(|_, b| b), &czi_xml(8, 8, None), &[])
}

/// The colour of [`quad`] at (x, y), white outside.
fn quad_px(x: i64, y: i64) -> [u8; 3] {
    match (x, y) {
        (0..4, 0..4) => RED,
        (4..8, 0..4) => GREEN,
        (0..4, 4..8) => BLUE,
        (4..8, 4..8) => GREY,
        _ => WHITE,
    }
}

fn check(img: &Image, x: i64, y: i64, want: impl Fn(i64, i64) -> [u8; 3]) {
    for yy in 0..i64::from(img.height) {
        for xx in 0..i64::from(img.width) {
            let i = ((yy * i64::from(img.width) + xx) * 3) as usize;
            assert_eq!(
                img.data[i..i + 3],
                want(x + xx, y + yy),
                "pixel ({}, {})",
                x + xx,
                y + yy
            );
        }
    }
}

fn open_err(p: &Path) -> Error {
    match Slide::open(p) {
        Ok(_) => panic!("{} opened", p.display()),
        Err(e) => e,
    }
}

/// Segment positions of the file header that lead nowhere: outside the file, overflowing,
/// zero, or on a segment of another kind.
#[rstest]
#[case::directory_zero(DIRECTORY, Some(0), "outside the file")]
#[case::directory_past_the_end(DIRECTORY, None, "outside the file")]
#[case::directory_overflows(DIRECTORY, Some(u64::MAX), "outside the file")]
#[case::directory_on_the_metadata(DIRECTORY, Some(1), "no ZISRAWDIRECTORY segment")]
#[case::metadata_past_the_end(METADATA, None, "outside the file")]
#[case::metadata_on_the_directory(METADATA, Some(2), "no ZISRAWMETADATA segment")]
#[timeout(Duration::from_secs(30))]
fn header_positions_leading_nowhere(
    #[case] field: usize,
    #[case] v: Option<u64>,
    #[case] what: &str,
) {
    let mut f = quad_bytes();
    // None: the file's length; 1: the metadata segment; 2: the directory
    let v = match v {
        None => f.len() as u64,
        Some(1) => u64_at(&f, METADATA),
        Some(2) => u64_at(&f, DIRECTORY),
        Some(v) => v,
    };
    set_u64(&mut f, field, v);
    let (p, _d) = write("header", f);
    let e = open_err(&p);
    assert!(matches!(e, Error::Corrupt(_)), "{e}");
    assert!(e.to_string().contains(what), "{e}");
}

/// Directory entry counts that do not match the entries: refused at open.
#[rstest]
#[case::negative(-1, "subblock directory of -1 entries")]
#[case::more_than_written(5, "directory entry 4")]
#[case::far_more(1_000_000, "subblock directory of 1000000 entries")]
#[case::fewer(3, "bytes after the subblock directory")]
#[timeout(Duration::from_secs(30))]
fn directory_counts(#[case] count: i32, #[case] what: &str) {
    let mut f = quad_bytes();
    let dir = u64_at(&f, DIRECTORY) as usize;
    set_i32(&mut f, dir + 32, count);
    let (p, _d) = write("count", f);
    let e = open_err(&p);
    assert!(matches!(e, Error::Corrupt(_)), "{e}");
    assert!(e.to_string().contains(what), "{e}");
}

#[test]
fn no_subblocks() {
    let (p, _d) = write("none", czi_bytes(&[], &czi_xml(8, 8, None), &[]));
    let e = open_err(&p);
    assert!(e.to_string().contains("no subblocks"), "{e}");
}

/// Fields of a directory entry (offsets in the entry; dimensions X, Y, C from 32, 20 bytes
/// each: name, start at 4, size at 8, stored size at 16) out of range.
#[rstest]
#[case::schema(0, -1, "not a DV entry")]
#[case::position_past_the_end(6, i32::MAX, "outside the file")]
#[case::dimensions_65(28, 65, "65 dimensions")]
#[case::dimensions_negative(28, -1, "-1 dimensions")]
#[case::x_stored_zero(32 + 16, 0, "X of size")]
#[case::x_downsample_huge(32 + 8, i32::MAX, "X of size")]
#[case::y_size_negative(52 + 8, -4, "Y of size")]
#[case::channel_1(72 + 4, 1, "planes other than 0")]
#[timeout(Duration::from_secs(30))]
fn bad_directory_entries(#[case] at: usize, #[case] v: i32, #[case] what: &str) {
    let mut f = quad_bytes();
    let e0 = entry_at(&f, 2);
    match at {
        // the position is a u64
        6 => set_u64(&mut f, e0 + 6, v as u64),
        _ => set_i32(&mut f, e0 + at, v),
    }
    let (p, _d) = write("entry", f);
    let e = open_err(&p);
    assert!(
        matches!(e, Error::Corrupt(_) | Error::Unsupported { .. }),
        "{e}"
    );
    assert!(e.to_string().contains(what), "{e}");
}

/// Metadata the open refuses: sizes out of range, nesting bombs, not UTF-8, a negative length.
#[rstest]
#[case::width_past_2_31(czi_xml((1 << 31) + 1, 8, None), "image of")]
#[case::zero_height(czi_xml(8, 0, None), "image of")]
#[case::zero_scenes(czi_xml(8, 8, Some(0)), "scenes")]
#[case::nesting_bomb(format!("{}{}", "<a>".repeat(100), "</a>".repeat(100)), "nested deeper")]
#[case::not_xml("<ImageDocument><Metadata>".into(), "CZI metadata")]
#[timeout(Duration::from_secs(30))]
fn bad_metadata(#[case] xml: String, #[case] what: &str) {
    let (p, _d) = write("meta", czi_bytes(&quad(|_, b| b), &xml, &[]));
    let e = open_err(&p);
    assert!(matches!(e, Error::Corrupt(_)), "{e}");
    assert!(e.to_string().contains(what), "{e}");
}

#[rstest]
#[case::not_utf8(|f: &mut Vec<u8>, m: usize| f[m + 288 + 2] = 0xff, "not UTF-8")]
#[case::negative_length(|f: &mut Vec<u8>, m: usize| set_i32(f, m + 32, -5), "metadata of -5 bytes")]
#[case::length_past_the_end(|f: &mut Vec<u8>, m: usize| set_i32(f, m + 32, i32::MAX), "metadata of 2147483647 bytes")]
#[timeout(Duration::from_secs(30))]
fn bad_metadata_segments(#[case] patch: fn(&mut Vec<u8>, usize), #[case] what: &str) {
    let mut f = quad_bytes();
    let m = u64_at(&f, METADATA) as usize;
    patch(&mut f, m);
    let (p, _d) = write("metaseg", f);
    let e = open_err(&p);
    assert!(e.to_string().contains(what), "{e}");
}

/// A metadata size of 2^31 x 8 (the largest allowed) with one subblock: a region far out on the
/// level is background, read without allocating the level.
#[rstest]
#[timeout(Duration::from_secs(30))]
fn a_level_of_2_31_columns() {
    let b = CziBlock {
        scene: None,
        ..block(0, 0, (4, 4), 1, 0, None, RED)
    };
    let (p, _d) = write("wide", czi_bytes(&[b], &czi_xml(1 << 31, 8, None), &[]));
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.dimensions(), (1 << 31, 8));
    check(
        &s.read_region(0, (1 << 31) - 6, 0, 8, 8).unwrap(),
        0,
        0,
        |_, _| WHITE,
    );
    check(&s.read_region(0, -2, -2, 8, 8).unwrap(), -2, -2, |x, y| {
        if (0..4).contains(&x) && (0..4).contains(&y) {
            RED
        } else {
            WHITE
        }
    });
}

/// The tiles of [`quad`] other than `bad` read, before and after `bad` fails, also from other
/// threads at the same time; `bad` fails every time.
fn bad_block_fails_alone(s: &Slide, bad: usize) {
    let corners = [(0, 0), (4, 0), (0, 4), (4, 4)];
    let good = |s: &Slide| {
        for (i, &(x, y)) in corners.iter().enumerate() {
            if i != bad {
                check(&s.read_region(0, x, y, 4, 4).unwrap(), x, y, quad_px);
            }
        }
    };
    good(s);
    let (bx, by) = corners[bad];
    std::thread::scope(|sc| {
        for k in 0..8 {
            sc.spawn(move || {
                if k % 2 == 0 {
                    assert!(s.read_region(0, bx, by, 4, 4).is_err());
                } else {
                    good(s);
                }
            });
        }
    });
    assert!(s.read_region(0, 0, 0, 8, 8).is_err());
    good(s);
}

/// A zstd subblock inflating to far more than its pixels (1 MiB of zeros for 48 bytes): a
/// decode error, without inflating it whole; the other subblocks read.
#[rstest]
#[timeout(Duration::from_secs(30))]
fn a_zstd_bomb_fails_alone() {
    let blocks = quad(|i, b| {
        if i == 1 {
            CziBlock {
                compression: 5,
                data: zstd::bulk::compress(&vec![0u8; 1 << 20], 19).unwrap(),
                ..b
            }
        } else {
            b
        }
    });
    let (p, _d) = write("bomb", czi_bytes(&blocks, &czi_xml(8, 8, None), &[]));
    let s = Slide::open(&p).unwrap();
    let e = s.read_region(0, 4, 0, 4, 4).unwrap_err();
    assert!(matches!(unshared(&e), Error::Decode { .. }), "{e}");
    bad_block_fails_alone(&s, 1);
}

/// The data size of a subblock's segment that cannot be right (negative, past the end of the
/// file, `i64::MAX`, zero), its metadata size (negative, `i32::MAX`, or past the bytes fetched
/// for the subblock: they stop 64 KiB after its fixed header), or a directory entry leading to
/// another kind of segment: that subblock fails, the others read.
#[rstest]
#[case::negative_size(|f: &mut Vec<u8>, seg: usize| set_u64(f, seg + 40, 1 << 63))]
#[case::size_past_the_end(|f: &mut Vec<u8>, seg: usize| { let n = f.len() as u64; set_u64(f, seg + 40, n) })]
#[case::size_i64_max(|f: &mut Vec<u8>, seg: usize| set_u64(f, seg + 40, i64::MAX as u64))]
#[case::size_u64_max(|f: &mut Vec<u8>, seg: usize| set_u64(f, seg + 40, u64::MAX))]
#[case::size_zero(|f: &mut Vec<u8>, seg: usize| set_u64(f, seg + 40, 0))]
#[case::not_a_subblock(|f: &mut Vec<u8>, seg: usize| f[seg..seg + 4].copy_from_slice(b"XXXX"))]
#[case::metadata_size_negative(|f: &mut Vec<u8>, seg: usize| set_i32(f, seg + 32, -1))]
#[case::metadata_size_i32_max(|f: &mut Vec<u8>, seg: usize| set_i32(f, seg + 32, i32::MAX))]
#[case::metadata_past_the_fetch(|f: &mut Vec<u8>, seg: usize| set_i32(f, seg + 32, 1 << 17))]
#[timeout(Duration::from_secs(30))]
fn a_bad_subblock_segment_fails_alone(#[case] patch: fn(&mut Vec<u8>, usize)) {
    let mut f = quad_bytes();
    let seg = u64_at(&f, entry_at(&f, 2) + 6) as usize;
    patch(&mut f, seg);
    let (p, _d) = write("badseg", f);
    let s = Slide::open(&p).unwrap();
    let e = s.read_region(0, 0, 4, 4, 4).unwrap_err();
    assert!(
        matches!(unshared(&e), Error::Corrupt(_) | Error::Decode { .. }),
        "{e}"
    );
    bad_block_fails_alone(&s, 2);
}

/// One entry of the attachment directory that is damaged (its segment past the end of the file,
/// or not of schema A1): attachments are optional; the slide opens without that one, the label
/// next to it is still listed, and the pyramid reads. Intact, the preview is listed (a JPEG is
/// listed by its attachment entry).
#[rstest]
#[case::intact(|_: &mut Vec<u8>, _: usize| {}, &["label", "macro"])]
#[case::past_the_end(|f: &mut Vec<u8>, e: usize| { let n = f.len() as u64; set_u64(f, e + 12, n + 100) }, &["label"])]
#[case::position_u64_max(|f: &mut Vec<u8>, e: usize| set_u64(f, e + 12, u64::MAX), &["label"])]
#[case::not_a1(|f: &mut Vec<u8>, e: usize| f[e..e + 2].copy_from_slice(b"ZZ"), &["label"])]
#[timeout(Duration::from_secs(30))]
fn a_damaged_attachment_entry_fails_alone(
    #[case] patch: fn(&mut Vec<u8>, usize),
    #[case] listed: &[&str],
) {
    let label = czi_bytes(
        &[block(0, 0, (3, 2), 1, 0, None, GREEN)],
        &czi_xml(3, 2, None),
        &[],
    );
    let mut f = czi_bytes(
        &quad(|_, b| b),
        &czi_xml(8, 8, None),
        &[
            ("Label", "CZI", label),
            ("SlidePreview", "JPG", vec![1, 2, 3]),
        ],
    );
    // the second entry (the preview), after the 32-byte header and 256 bytes of data
    let entry = u64_at(&f, ATTACHMENTS) as usize + 288 + 128;
    patch(&mut f, entry);
    let (p, _d) = write("attach", f);
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.associated_images(), listed);
    check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, quad_px);
    // the damaged JPEG, when listed, fails when read
    if listed.contains(&"macro") {
        assert!(s.read_associated_image("macro").is_err());
    }
}

// --- damaged slides ---

/// A CZI of two scenes, a pyramid level, a zstd subblock and an embedded label, all inside the
/// damaged head: directory entries, segment sizes and the metadata XML are what gets damaged.
#[rstest]
#[timeout(Duration::from_secs(300))]
fn damaged_czi_fails_cleanly() {
    let block = |x, scene, ds, compression, data: Vec<u8>| CziBlock {
        pixel_type: 3,
        compression,
        x,
        y: 0,
        w: 8,
        h: 4,
        ds,
        scene: Some(scene),
        m: Some(0),
        data,
    };
    let raw = vec![7u8; 8 * 4 * 3];
    let z = zstd::bulk::compress(&raw, 3).unwrap();
    let label = czi_bytes(&[block(0, 0, 1, 0, raw.clone())], &czi_xml(8, 4, None), &[]);
    let bytes = czi_bytes(
        &[
            block(-20, 0, 1, 0, raw.clone()),
            block(0, 1, 1, 5, z),
            block(-20, 0, 2, 0, raw.clone()),
            block(0, 1, 2, 0, raw),
        ],
        &czi_xml(28, 4, Some(2)),
        &[("Label", "CZI", label)],
    );
    crate::formats::restart_damage::run(
        &[("slide.czi", bytes)],
        "slide.czi",
        4 << 10,
        1500,
        0x3c6e_f372,
    );
}

/// A JPEG XR stream damaged anywhere: the slide preview of the OpenSlide CZI samples (1.8 MB,
/// one 1260 x 615 BGR48 subblock). The codec, not the container, is what this damages: most
/// bytes are the stream.
#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn damaged_jpeg_xr_fails_cleanly() {
    let b = std::fs::read(lamelle_testkit::slides::slide(
        "czi/Zeiss-5-SlidePreview-JXR.czi",
    ))
    .unwrap();
    let head = b.len();
    crate::formats::restart_damage::run(
        &[("preview.czi", b)],
        "preview.czi",
        head,
        200,
        0x6a09_e667,
    );
}

// --- hostile files ---

/// [`quad`], a JPEG preview and an embedded CZI label: every structure of the format.
fn full_bytes() -> Vec<u8> {
    let label = czi_bytes(
        &[block(0, 0, (3, 2), 1, 0, None, GREEN)],
        &czi_xml(3, 2, None),
        &[],
    );
    czi_bytes(
        &quad(|_, b| b),
        &czi_xml(8, 8, None),
        &[
            ("Label", "CZI", label),
            ("SlidePreview", "JPG", MACRO_JPEG.to_vec()),
        ],
    )
}

/// An open that failed: an error of the file, never a bug of the library.
fn bad_input(r: Result<crate::api::Slide>, what: &str) -> Error {
    match r {
        Ok(_) => panic!("{what}: opened"),
        Err(e) => {
            assert!(
                matches!(
                    e.kind(),
                    ErrorKind::BadInput | ErrorKind::Unsupported | ErrorKind::NotFound
                ),
                "{what}: {e} ({:?})",
                e.kind()
            );
            e
        }
    }
}

/// The file cut at every byte, the structure boundaries among them (the file header, each
/// subblock segment, the metadata, the attachments, the directory, the attachment directory,
/// each segment's header and fixed part): the attachment directory comes last, so no cut
/// opens; each fails with an error of the file.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn truncated_anywhere() {
    let f = full_bytes();
    let blob = |n: usize| -> Arc<dyn Blob> { Arc::new(MemBlob::new(f[..n].to_vec())) };
    let e = engine();
    for n in 0..f.len() {
        bad_input(e.open(Location::Blob(blob(n))), &format!("cut at {n}"));
    }
    // the whole file opens
    e.open(Location::Blob(blob(f.len()))).unwrap();
}

/// Where a test patches the full file: the segment of a structure, by its position.
#[derive(Clone, Copy, Debug)]
enum At {
    Header,
    Directory,
    Metadata,
    AttDir,
    /// Entry `i` of the subblock directory.
    Entry(usize),
    /// The segment of subblock `i`.
    Subblock(usize),
    /// Entry `i` of the attachment directory (0 the label, 1 the preview).
    AttEntry(usize),
    /// The segment of attachment `i`.
    Attachment(usize),
}

impl At {
    fn pos(self, f: &[u8]) -> usize {
        let att_entry = |i: usize| u64_at(f, ATTACHMENTS) as usize + 288 + 128 * i;
        match self {
            At::Header => 0,
            At::Directory => u64_at(f, DIRECTORY) as usize,
            At::Metadata => u64_at(f, METADATA) as usize,
            At::AttDir => u64_at(f, ATTACHMENTS) as usize,
            At::Entry(i) => entry_at(f, i),
            At::Subblock(i) => u64_at(f, entry_at(f, i) + 6) as usize,
            At::AttEntry(i) => att_entry(i),
            At::Attachment(i) => u64_at(f, att_entry(i) + 12) as usize,
        }
    }
}

/// What a patched file does.
#[derive(Clone, Copy, Debug)]
enum Outcome {
    /// The open fails with an error of the file.
    Refused,
    /// It opens, every subblock reads, these associated images are listed.
    Opens(&'static [&'static str]),
    /// It opens with both associated images, subblock 2 fails when read, the others read.
    Block2Fails,
}

/// Counts and offsets at `i32::MAX`, `u64::MAX` and other extremes, zero sizes, positions
/// pointing at the segment itself or at another kind, in every structure of [`full_bytes`]:
/// a clean error at open, a subblock that fails alone, or an associated image left out.
#[rstest]
// file header
#[case::metadata_u64_max(At::Header, METADATA, 8, u64::MAX, Outcome::Refused)]
#[case::attdir_u64_max(At::Header, ATTACHMENTS, 8, u64::MAX, Outcome::Refused)]
#[case::attdir_i32_max(At::Header, ATTACHMENTS, 8, i32::MAX as u64, Outcome::Refused)]
#[case::no_attdir(At::Header, ATTACHMENTS, 8, 0, Outcome::Opens(&[]))]
// directory segment
#[case::directory_used_u64_max(At::Directory, 24, 8, u64::MAX, Outcome::Refused)]
#[case::directory_used_zero(At::Directory, 24, 8, 0, Outcome::Refused)]
#[case::directory_count_i32_max(At::Directory, 32, 4, i32::MAX as u64, Outcome::Refused)]
#[case::directory_count_zero(At::Directory, 32, 4, 0, Outcome::Refused)]
// metadata segment
#[case::metadata_length_zero(At::Metadata, 32, 4, 0, Outcome::Refused)]
#[case::metadata_used_u64_max(At::Metadata, 24, 8, u64::MAX, Outcome::Opens(&["label", "macro"]))]
// directory entries
#[case::entry_position_u64_max(At::Entry(2), 6, 8, u64::MAX, Outcome::Refused)]
#[case::entry_on_itself(At::Entry(2), 6, 8, u64::MAX - 1, Outcome::Block2Fails)]
#[case::entry_on_the_header(At::Entry(2), 6, 8, 0, Outcome::Block2Fails)]
#[case::entry_x_start_i32_max(At::Entry(2), 32 + 4, 4, i32::MAX as u64, Outcome::Opens(&["label", "macro"]))]
#[case::entry_x_start_i32_min(At::Entry(2), 32 + 4, 4, 0x8000_0000, Outcome::Opens(&["label", "macro"]))]
#[case::entry_x_size_and_stored_i32_max(At::Entry(2), 32 + 8, 12, u64::MAX, Outcome::Refused)]
#[case::entry_y_stored_zero(At::Entry(2), 52 + 16, 4, 0, Outcome::Refused)]
#[case::entry_dimensions_zero(At::Entry(2), 28, 4, 0, Outcome::Refused)]
#[case::entry_pixel_type_i32_max(At::Entry(2), 2, 4, i32::MAX as u64, Outcome::Refused)]
#[case::entry_compression_i32_max(At::Entry(2), 18, 4, i32::MAX as u64, Outcome::Refused)]
// subblock segments
#[case::subblock_used_u64_max(At::Subblock(2), 24, 8, u64::MAX, Outcome::Opens(&["label", "macro"]))]
#[case::subblock_used_zero(At::Subblock(2), 24, 8, 0, Outcome::Opens(&["label", "macro"]))]
// attachment directory
#[case::attdir_count_i32_max(At::AttDir, 32, 4, i32::MAX as u64, Outcome::Refused)]
#[case::attdir_count_negative(At::AttDir, 32, 4, u64::from(u32::MAX), Outcome::Refused)]
#[case::attdir_count_zero(At::AttDir, 32, 4, 0, Outcome::Opens(&[]))]
// attachment entries and segments
#[case::label_on_the_attdir(At::AttEntry(0), 12, 8, u64::MAX - 2, Outcome::Opens(&["macro"]))]
#[case::jpeg_length_i32_max(At::Attachment(1), 32, 4, i32::MAX as u64, Outcome::Opens(&["label"]))]
#[case::jpeg_length_zero(At::Attachment(1), 32, 4, 0, Outcome::Opens(&["label", "macro"]))]
#[case::label_directory_u64_max(At::Attachment(0), 288 + DIRECTORY, 8, u64::MAX, Outcome::Opens(&["macro"]))]
#[case::label_directory_is_the_slide(At::Attachment(0), 288 + DIRECTORY, 8, u64::MAX - 3, Outcome::Opens(&["macro"]))]
#[timeout(Duration::from_secs(30))]
fn hostile_fields(
    #[case] at: At,
    #[case] offset: usize,
    #[case] len: usize,
    #[case] v: u64,
    #[case] outcome: Outcome,
) {
    let mut f = full_bytes();
    let pos = at.pos(&f);
    // markers of positions known only here
    let v = match v {
        // the entry's own segment: the directory
        v if v == u64::MAX - 1 => u64_at(&f, DIRECTORY),
        // the attachment directory
        v if v == u64::MAX - 2 => u64_at(&f, ATTACHMENTS),
        // the slide's directory, relative to the label's start
        v if v == u64::MAX - 3 => u64_at(&f, DIRECTORY) - (pos as u64 + 288),
        v => v,
    };
    match len {
        4 => set_i32(&mut f, pos + offset, v as u32 as i32),
        8 => set_u64(&mut f, pos + offset, v),
        // size and stored size of a dimension, both
        _ => {
            set_i32(&mut f, pos + offset, i32::MAX);
            set_i32(&mut f, pos + offset + 8, i32::MAX);
        }
    }
    let what = format!("{at:?} + {offset} = {v}");
    let r = open_bytes(f, Limits::DEFAULT);
    match outcome {
        Outcome::Refused => {
            bad_input(r, &what);
        }
        Outcome::Opens(names) => {
            let s = Slide(r.unwrap_or_else(|e| panic!("{what}: {e}")));
            assert_eq!(s.associated_images(), names, "{what}");
            for n in names {
                let _ = s.read_associated_image(n);
            }
            for (l, lv) in s.levels().iter().enumerate() {
                let _ = s.read_region(l, -2, -2, lv.width as u32 + 4, lv.height as u32 + 4);
            }
        }
        Outcome::Block2Fails => {
            let s = Slide(r.unwrap_or_else(|e| panic!("{what}: {e}")));
            assert_eq!(s.associated_images(), ["label", "macro"], "{what}");
            let e = s.read_region(0, 0, 4, 4, 4).unwrap_err();
            assert!(matches!(unshared(&e), Error::Corrupt(_)), "{what}: {e}");
            bad_block_fails_alone(&s, 2);
        }
    }
}

/// Sizes at each limit and one over: the pixels of an uncompressed subblock (`decode_pixels`,
/// at open) and the bytes fetched for it (`tile_bytes`, at read: its segment's 288-byte fixed
/// part, 11 bytes of metadata, 48 of data).
#[rstest]
#[case::decode_pixels(Limits { decode_pixels: 16, ..Limits::DEFAULT }, true)]
#[case::decode_pixels_one_over(Limits { decode_pixels: 15, ..Limits::DEFAULT }, false)]
#[case::tile_bytes(Limits { tile_bytes: ByteSize::bytes(347), ..Limits::DEFAULT }, true)]
#[case::tile_bytes_one_over(Limits { tile_bytes: ByteSize::bytes(346), ..Limits::DEFAULT }, false)]
#[timeout(Duration::from_secs(30))]
fn sizes_at_the_limits(#[case] limits: Limits, #[case] reads: bool) {
    let r = open_bytes(quad_bytes(), limits);
    if limits.tile_bytes != Limits::DEFAULT.tile_bytes {
        // refused at read, by the plan
        let s = Slide(r.unwrap());
        match s.read_region(0, 0, 0, 8, 8) {
            Ok(img) => {
                assert!(reads, "read under {limits:?}");
                check(&img, 0, 0, quad_px);
            }
            Err(e) => {
                assert!(!reads, "{e}");
                assert!(
                    matches!(
                        unshared(&e),
                        Error::LimitExceeded {
                            limit: Limit::TileBytes,
                            ..
                        }
                    ),
                    "{e}"
                );
            }
        }
    } else if reads {
        let s = Slide(r.unwrap());
        check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, quad_px);
    } else {
        bad_input(r, "decode_pixels one under a subblock");
    }
}

// --- I/O faults at open ---

/// A blob that holds nothing in memory (every read is a fetch), whose fetches fail from the
/// `from`-th on: that one only, or every one after it too when `sticky`.
struct Faulty {
    inner: MemBlob,
    from: usize,
    sticky: bool,
    calls: AtomicUsize,
}

impl Blob for Faulty {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == self.from || (self.sticky && n > self.from) {
            let e = StorageError::of(StorageClass::Server, "faulty.czi");
            return Box::pin(ready(Err(Error::Storage(e))));
        }
        self.inner.get(ranges, why)
    }
}

/// An I/O error at each read of an open, alone or with every read after it: the open fails
/// with the storage error, never a panic, or (the reads it needs done) opens the whole slide:
/// every level and associated image, none left out for an error of the storage.
#[rstest]
#[timeout(Duration::from_secs(60))]
fn an_io_error_at_open_fails_the_open(#[values(true, false)] sticky: bool) {
    let f = full_bytes();
    let want = Slide(open_bytes(f.clone(), Limits::DEFAULT).unwrap());
    let mut failed = 0;
    for from in 0..256 {
        let blob = Arc::new(Faulty {
            inner: MemBlob::new(f.clone()),
            from,
            sticky,
            calls: AtomicUsize::new(0),
        });
        match engine().open(Location::Blob(blob.clone())) {
            Err(e) => {
                assert!(
                    matches!(unshared(&e), Error::Storage(_)),
                    "fault at read {from}: {e}"
                );
                failed += 1;
            }
            Ok(s) => {
                let s = Slide(s);
                assert_eq!(
                    s.associated_images(),
                    want.associated_images(),
                    "fault at read {from} (sticky {sticky})"
                );
                assert_eq!(s.levels(), want.levels(), "fault at read {from}");
                if blob.calls.load(Ordering::SeqCst) <= from {
                    // the open made fewer reads: no fault reached it, nor will one
                    assert!(failed > 0, "no read of the open failed");
                    return;
                }
            }
        }
    }
    panic!("the open made 256 reads or more");
}

// --- against the golden tables ---

/// A label (an embedded CZI) and a preview and a thumbnail (JPEG) next to [`quad`].
fn with_attachments() -> Vec<u8> {
    let label = czi_bytes(
        &[block(0, 0, (3, 2), 1, 0, None, GREEN)],
        &czi_xml(3, 2, None),
        &[],
    );
    czi_bytes(
        &quad(|_, b| b),
        &czi_xml(8, 8, None),
        &[
            ("Label", "CZI", label),
            ("SlidePreview", "JPG", MACRO_JPEG.to_vec()),
            ("Thumbnail", "JPG", MACRO_JPEG.to_vec()),
        ],
    )
}

/// Camera tiles of 16 x 12 every 10 x 8 pixels, overlapping on all sides, mosaic indices in a
/// scrambled order; a level of downsample 2 at odd level-0 positions.
fn overlapping_tiles() -> Vec<u8> {
    let colours = [RED, GREEN, BLUE, GREY];
    let mut blocks = Vec::new();
    for j in 0..3 {
        for i in 0..4 {
            let k = j * 4 + i;
            blocks.push(block(
                10 * i,
                8 * j,
                (16, 12),
                1,
                0,
                Some((k * 7) % 12),
                colours[k as usize % 4],
            ));
        }
    }
    blocks.push(block(1, 1, (23, 13), 2, 0, None, GREY));
    czi_bytes(&blocks, &czi_xml(46, 28, None), &[])
}

/// The segments of the subblocks, then the items of each level and their spatial index, are charged
/// against `tile_table_bytes` before they are built: the least budget that opens is what they are
/// charged, one byte less is refused.
#[rstest]
#[case::quad(quad_bytes(), 4, 1)]
#[case::two_scenes(two_scenes(), 6, 2)]
#[case::overlapping_tiles(overlapping_tiles(), 13, 2)]
fn the_tables_of_the_subblocks_are_charged(
    #[case] bytes: Vec<u8>,
    #[case] subblocks: u64,
    #[case] levels: usize,
) {
    use crate::formats::placed::{least_table_budget, placed_charge};
    let (least, s) = least_table_budget(|b| {
        open_bytes(
            bytes.clone(),
            Limits {
                tile_table_bytes: ByteSize::bytes(b),
                ..Limits::DEFAULT
            },
        )
    });
    let (charge, placed) = placed_charge(&s);
    assert_eq!(placed, levels);
    let segment = size_of::<Option<super::reader::Segment>>() as u64;
    assert_eq!(least, subblocks * segment + charge);
}

/// A slide has at most 64 levels: subblocks of more downsamples are refused before the levels
/// are built, each by a pass over every subblock.
#[rstest]
#[case::the_most(64, true)]
#[case::one_more(65, false)]
fn more_than_64_downsamples_are_refused(#[case] downsamples: u32, #[case] opens: bool) {
    let blocks: Vec<CziBlock> = (1..=downsamples)
        .map(|ds| CziBlock {
            scene: None,
            ..block(0, 0, (1, 1), ds, 0, None, RED)
        })
        .collect();
    let slide = open_bytes(
        czi_bytes(&blocks, &czi_xml(100, 100, None), &[]),
        Limits::DEFAULT,
    );
    match slide {
        Ok(s) => assert!(opens, "opened with {} levels", s.levels().len()),
        Err(e) => {
            assert!(!opens, "{e}");
            assert!(e.to_string().contains("more than 64 levels"), "{e}");
        }
    }
}

/// A read planning few tiles may meet many more index entries: 300 subblocks piled at the origin
/// and one at x 600 of a crafted CZI. Under `planned_tiles` 4 a small window beside the pile,
/// meeting its 300 entries and none of its items, reads (background), and so does the window at x
/// 600: the cap on entries has a floor of 2^20 whatever `planned_tiles`.
#[test]
fn a_read_beside_a_pile_planning_few_tiles_reads() {
    let mut blocks: Vec<CziBlock> = (0..300)
        .map(|_| CziBlock {
            scene: None,
            ..block(0, 0, (4, 4), 1, 0, None, RED)
        })
        .collect();
    blocks.push(CziBlock {
        scene: None,
        ..block(600, 0, (4, 4), 1, 0, None, GREEN)
    });
    let bytes = czi_bytes(&blocks, &czi_xml(604, 4, None), &[]);
    let tight = Limits {
        planned_tiles: 4,
        ..Limits::DEFAULT
    };
    let s = open_bytes(bytes, tight).unwrap();
    let beside = s.read(crate::ReadRequest::at_level(0, 8, 0, 8, 4)).unwrap();
    assert!(beside.as_bytes().iter().all(|&b| b == 255));
    let far = s
        .read(crate::ReadRequest::at_level(0, 600, 0, 4, 4))
        .unwrap();
    assert_eq!(&far.as_bytes()[..3], &GREEN);
}

/// A read looks at a bounded number of the spatial index's entries:
/// 16,500 subblocks of 4,096 x 4,096 piled at the origin of a crafted CZI (their bytes absent),
/// each filed in 64 buckets. Under `planned_tiles` 16,500 the whole level plans its 16,500
/// tiles, within the limit, but meets 1,056,000 entries, past the cap's floor of 2^20: refused
/// before any tile is fetched, the entries met over the cap.
#[test]
fn a_read_of_a_pile_of_large_subblocks_is_bounded() {
    let n = 16_500u64;
    let blocks: Vec<CziBlock> = (0..n)
        .map(|_| CziBlock {
            w: 4096,
            h: 4096,
            data: Vec::new(),
            scene: None,
            ..block(0, 0, (1, 1), 1, 0, None, RED)
        })
        .collect();
    let bytes = czi_bytes(&blocks, &czi_xml(4096, 4096, None), &[]);
    // all its tiles may be planned; the cap is then its floor, 2^20 entries
    let limits = Limits {
        planned_tiles: n,
        ..Limits::DEFAULT
    };
    let s = open_bytes(bytes, limits).unwrap();
    let crate::core::source::Layout::Placed { items, spatial, .. } =
        &s.state().desc.images[0].levels[0].layout
    else {
        panic!("not placed")
    };
    let whole = crate::core::geom::Rect::new(0, 0, 4096, 4096);
    assert_eq!(
        (items.len() as u64, spatial.entries_under(whole)),
        (n, n * 64)
    );
    let e = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 4096, 4096))
        .unwrap_err();
    assert!(
        matches!(
            unshared(&e),
            Error::LimitExceeded {
                limit: Limit::PlannedTiles,
                value,
                max: 1_048_576,
            } if *value == n * 64
        ),
        "{e:?}"
    );
}

/// The pixels a read of one point decodes are bounded: subblocks of 4,096 x 4,096 (2^24 pixels)
/// piled at the origin of a crafted CZI, their bytes absent. 32 of them are fetched and fail to
/// decode; 33 are refused before anything is fetched.
#[rstest]
#[case::the_most(32, false)]
#[case::one_more(33, true)]
fn a_pile_of_subblocks_under_one_point_is_bounded(#[case] n: usize, #[case] refused: bool) {
    let blocks: Vec<CziBlock> = (0..n)
        .map(|_| CziBlock {
            w: 4096,
            h: 4096,
            data: Vec::new(),
            scene: None,
            ..block(0, 0, (1, 1), 1, 0, None, RED)
        })
        .collect();
    let bytes = czi_bytes(&blocks, &czi_xml(4096, 4096, None), &[]);
    let s = open_bytes(bytes, Limits::DEFAULT).unwrap();
    let e = s
        .read(crate::ReadRequest::at_level(0, 9, 9, 1, 1))
        .unwrap_err();
    assert_eq!(
        matches!(
            unshared(&e),
            Error::LimitExceeded {
                limit: Limit::DecodePixels,
                value: 553_648_128,
                ..
            }
        ),
        refused,
        "{e:?}"
    );
}

/// Every level, its geometry, the properties, the data regions, the associated images and
/// windows of every level, cold and warm, equal to the recorded answers; from the file, an
/// in-memory directory and, with the feature, a store.
#[rstest]
#[case::bgr24_raw(quad_bytes())]
#[case::bgr48_raw(codec_slide(4, 0))]
#[case::bgr48_zstd0(codec_slide(4, 5))]
#[case::bgr48_zstd1_hilo(codec_slide(4, 6))]
#[case::bgr24_zstd0(codec_slide(3, 5))]
#[case::two_scenes(two_scenes())]
#[case::overlapping_tiles(overlapping_tiles())]
#[case::embedded_czi_and_jpeg(with_attachments())]
#[timeout(Duration::from_secs(60))]
fn reads_as_recorded(#[case] bytes: Vec<u8>) {
    let (p, d) = write("golden", bytes);
    same_as_recorded(&p, &d, "slide.czi");
}

/// A subblock of 3 MiB (1024 x 1024 BGR24, uncompressed) among small ones, read without a map:
/// with pread and from a store, as recorded.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn a_large_subblock_reads_without_a_map() {
    let big: Vec<u8> = (0..1024 * 1024u32)
        .flat_map(|i| [(i % 251) as u8, (i / 1024 % 253) as u8, (i % 7 * 30) as u8])
        .collect();
    let blocks = [
        block(0, 0, (16, 16), 1, 0, None, RED),
        CziBlock {
            data: big,
            ..block(16, 0, (1024, 1024), 1, 0, None, GREEN)
        },
        block(0, 1024, (16, 16), 1, 0, None, BLUE),
    ];
    let (p, d) = write("large", czi_bytes(&blocks, &czi_xml(1040, 1040, None), &[]));
    golden_summary!("czi", &p);
    let gold = golden!("czi", &p).unwrap();
    let e = engine();
    let opened = vec![(
        "pread",
        e.open_with(&p, OpenOptions::default().with_mmap(false))
            .unwrap(),
    )];
    #[cfg(feature = "object-store")]
    let opened = {
        let mut opened = opened;
        let e = engine();
        let loc = in_store(&e, &d, "slide.czi");
        opened.push(("store", e.open(loc).unwrap()));
        opened
    };
    #[cfg(not(feature = "object-store"))]
    let _ = &d;
    for (how, s) in opened {
        for (x, y, w, h) in [(0, 0, 1040, 1040), (500, 500, 64, 64), (1030, 1020, 20, 20)] {
            let got = s.read(crate::ReadRequest::at_level(0, x, y, w, h)).unwrap();
            let want = gold.read_region(0, x, y, w, h).unwrap().data;
            assert!(got.as_bytes() == want, "{how} window {x},{y} {w}x{h}");
        }
    }
}

/// The real CZI samples of OpenSlide (`czi/` under `LAMELLE_TEST_DATA`): geometry, properties,
/// data regions, associated images and windows of every level (corners, middle) as
/// recorded.
#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn real_slides_read_as_recorded() {
    for rel in [
        "czi/Zeiss-5-SlidePreview-JXR.czi",
        "czi/Zeiss-5-SlidePreview-Zstd0.czi",
        "czi/Zeiss-5-SlidePreview-Zstd1-HiLo.czi",
        "czi/Zeiss-5-Flat.czi",
        "czi/Zeiss-5-Cropped.czi",
        "czi/Zeiss-5-JXR.czi",
        "czi/Zeiss-5-Uncompressed.czi",
    ] {
        let p = lamelle_testkit::slides::slide(rel);
        let gold = golden!("czi", &p).unwrap();
        let s = engine().open(&p).unwrap();
        compare(&gold, &s, rel, false);
        eprintln!("{rel}: identical");
    }
}

fn same_as_recorded(p: &Path, d: &TempDir, key: &str) {
    golden_summary!("czi", p);
    let gold = golden!("czi", p).unwrap();
    let dir = MemDir::new().with(key, std::fs::read(p).unwrap()).unwrap();
    let opened = vec![
        ("file", engine().open(p).unwrap()),
        (
            "dir",
            engine()
                .open(Location::Dir(Arc::new(dir), key.to_string()))
                .unwrap(),
        ),
    ];
    #[cfg(feature = "object-store")]
    let opened = {
        let mut opened = opened;
        let e = engine();
        let loc = in_store(&e, d, key);
        opened.push(("store", e.open(loc).unwrap()));
        opened
    };
    #[cfg(not(feature = "object-store"))]
    let _ = d;
    for (how, s) in opened {
        compare(&gold, &s, how, true);
    }
}

/// `s` against the recorded answers `gold`: whole levels when `whole`, windows otherwise.
fn compare(gold: &Stored, s: &crate::api::Slide, how: &str, whole: bool) {
    let geo = |l: &[Level]| -> Vec<_> {
        l.iter()
            .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
            .collect()
    };
    let want: Vec<_> = gold
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
        .collect();
    assert_eq!(geo(s.levels()), want, "{how}");
    assert_eq!(s.properties(), gold.properties(), "{how}");
    let names: Vec<String> = s.associated().iter().map(|a| a.name.clone()).collect();
    assert_eq!(names, gold.associated_images(), "{how}");
    for n in &names {
        assert!(
            s.read_associated(n).unwrap().as_bytes() == gold.read_associated_image(n).unwrap().data,
            "{how} {n}"
        );
    }
    for l in 0..want.len() {
        let got: Vec<_> = s
            .data_regions(l)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        let regions: Vec<_> = gold
            .data_regions(l)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        assert_eq!(got, regions, "{how} level {l}");
    }
    for pass in ["cold", "warm"] {
        for (l, &(w, h, ..)) in want.iter().enumerate() {
            let (w, h) = (w as i64, h as i64);
            let mut windows = vec![
                (-3, -5, 20, 30),
                (w / 2 - 3, h / 2 - 7, 9, 17),
                (w - 2, h - 2, 5, 5),
            ];
            if whole {
                windows.push((0, 0, w as u32, h as u32));
            } else {
                windows.extend([(0, 0, 512, 512), (w / 3, h / 3, 512, 512)]);
            }
            for (x, y, rw, rh) in windows {
                let got = s
                    .read(crate::ReadRequest::at_level(l, x, y, rw, rh))
                    .unwrap();
                let want = gold.read_region(l, x, y, rw, rh).unwrap().data;
                assert!(
                    got.as_bytes() == want,
                    "{how} {pass} level {l} window {x},{y} {rw}x{rh}"
                );
            }
        }
    }
}

/// The files of `d` in a new store in memory on `engine`; the location of `key`.
#[cfg(feature = "object-store")]
fn in_store(engine: &Engine, d: &TempDir, key: &str) -> Location {
    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    use crate::core::task::block_on;

    let mem = Arc::new(InMemory::new());
    for f in std::fs::read_dir(&d.0).unwrap() {
        let f = f.unwrap();
        let name = f.file_name().into_string().unwrap();
        let bytes = std::fs::read(f.path()).unwrap();
        block_on(mem.put(&ObjPath::from(name.as_str()), bytes.into())).unwrap();
    }
    let store: Arc<dyn ObjectStore> = mem;
    let host = format!("mem://czi-{}", d.0.file_name().unwrap().to_str().unwrap());
    let host = host.replace(['_', '.'], "-").to_lowercase();
    engine.remotes().with_client(&host, store).unwrap();
    Location::Url(format!("{host}/{key}"))
}

/// A JPEG attachment whose frame declares a side of 0 (a DNL height, or damaged) has no size
/// before its scan: listed with size 0, a JPEG decode error on each read, as recorded
/// (the shared associated-JPEG sizing).
#[test]
fn a_jpeg_attachment_frame_of_size_0_is_damaged() {
    use crate::formats::associated::frame_0::{SIDES, check, with_frame};
    for (w, h) in SIDES {
        let bytes = czi_bytes(
            &quad(|_, b| b),
            &czi_xml(8, 8, None),
            &[
                ("SlidePreview", "JPG", with_frame(MACRO_JPEG, w, h)),
                ("Thumbnail", "JPG", MACRO_JPEG.to_vec()),
            ],
        );
        let (p, _d) = write("jpeg-size-0", bytes);
        let s = engine().open(&p).unwrap();
        golden_summary!("czi", &p);
        let gold = golden!("czi", &p).unwrap();
        check(&s, &gold, "macro", &format!("{w}x{h}"));
        assert_eq!(s.read_associated("thumbnail").unwrap().width(), 24);
    }
}
