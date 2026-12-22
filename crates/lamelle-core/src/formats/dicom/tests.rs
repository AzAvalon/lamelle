//! The DICOM driver: edge cases and whole-file tests (through [`Slide`], a thin adapter with
//! per-call methods), series read against the golden tables from files and from a store, a long
//! walk over the fragments read in bounded pieces, damaged files and each open step failing.
//!
//! The files are written byte by byte, to probe the edges of the Part-10 parser and of the
//! frame index: implicit VR datasets, sparse tilings (positions past the grid, duplicates, more
//! positions than frames), Basic / Extended Offset Tables that lie, pixel data shorter than its
//! frames, truncated files, nesting bombs, and series where one bad file must not take the good
//! ones down with it. Frames are uncompressed or RLE Lossless: every pixel is known.

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use lamelle_testkit::{dicom::*, slides::TempDir};
use rstest::{fixture, rstest};

use crate::{
    ByteSize, Error, Location,
    api::Engine,
    core::{
        geom::Region,
        io::{Access, Blob, BoxFut, Dir, Entry, MemDir, Version},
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
    fn open(p: impl Into<Location>) -> crate::Result<Slide> {
        engine().open(p).map(Slide)
    }

    fn read_region(&self, l: usize, x: i64, y: i64, w: u32, h: u32) -> crate::Result<Image> {
        let i = self.0.read(crate::ReadRequest::at_level(l, x, y, w, h))?;
        Ok(Image {
            width: i.width(),
            height: i.height(),
            data: i.as_bytes().to_vec(),
        })
    }

    fn levels(&self) -> &[crate::Level] {
        self.0.levels()
    }

    fn dimensions(&self) -> (u64, u64) {
        (self.levels()[0].width, self.levels()[0].height)
    }

    fn associated_images(&self) -> Vec<String> {
        self.0.associated().iter().map(|a| a.name.clone()).collect()
    }

    fn read_associated_image(&self, name: &str) -> crate::Result<Image> {
        let i = self.0.read_associated(name)?;
        Ok(Image {
            width: i.width(),
            height: i.height(),
            data: i.as_bytes().to_vec(),
        })
    }

    fn data_regions(&self, level: usize) -> crate::Result<Vec<Region>> {
        self.0.data_regions(level)
    }
}

/// An engine of two decode threads.
fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// The error inside the errors other reads share.
fn inner(e: &Error) -> &Error {
    match e {
        Error::Shared(e) => inner(e),
        e => e,
    }
}

// --- edge cases ---

/// Files written in a directory of their own; the first is the one opened.
struct Series {
    dir: TempDir,
    first: PathBuf,
}

fn series(name: &str, files: &[(&str, Vec<u8>)]) -> Series {
    let dir = TempDir::new(&format!("dcm-{name}"));
    for (n, b) in files {
        std::fs::write(dir.0.join(n), b).unwrap();
    }
    let first = dir.0.join(files[0].0);
    Series { dir, first }
}

fn open_one(name: &str, d: &Dcm) -> (Slide, Series) {
    let s = series(name, &[("a.dcm", d.bytes())]);
    (Slide::open(s.first.as_path()).unwrap(), s)
}

/// The error opening `p`: it must not open.
fn open_err(p: &Path) -> Error {
    match Slide::open(p) {
        Ok(_) => panic!("{} opened", p.display()),
        Err(e) => e,
    }
}

fn at(img: &Image, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * img.width + x) * 3) as usize;
    img.data[i..i + 3].try_into().unwrap()
}

/// The level-0 pixel a full 2 x 2 grid of 4 x 4 frames shows at (x, y) of a `w` x `h` level:
/// frame `row * 2 + col`, background outside the level.
fn full_px(x: i64, y: i64, w: i64, h: i64) -> [u8; 3] {
    if x < 0 || y < 0 || x >= w || y >= h {
        return BG;
    }
    let f = (y / 4 * 2 + x / 4) as usize;
    px(f, (x % 4) as u32, (y % 4) as u32)
}

/// Every pixel of a region of level 0 against `want(level x, level y)`.
fn check(img: &Image, x: i64, y: i64, want: impl Fn(i64, i64) -> [u8; 3]) {
    for yy in 0..img.height {
        for xx in 0..img.width {
            let (lx, ly) = (x + i64::from(xx), y + i64::from(yy));
            assert_eq!(at(img, xx, yy), want(lx, ly), "pixel ({lx}, {ly})");
        }
    }
}

/// The files of directory `dir`, given by the application (a directory of its own, as in
/// WebAssembly), opened at `open` (a file of it, or the directory itself): the same levels and
/// pixels as from the local files.
fn same_through_dir(dir: &Path, open: &Path) {
    let mut mem = MemDir::new();
    for f in std::fs::read_dir(dir).unwrap() {
        let f = f.unwrap();
        let name = f.file_name().into_string().unwrap();
        mem = mem
            .with(&format!("s/{name}"), std::fs::read(f.path()).unwrap())
            .unwrap();
    }
    let rel = match open.strip_prefix(dir).unwrap().to_str().unwrap() {
        "" => "s".to_string(),
        name => format!("s/{name}"),
    };
    let local = Slide::open(open).unwrap();
    let given = Slide::open(Location::Dir(Arc::new(mem), rel)).unwrap();
    let dims = |s: &Slide| -> Vec<_> { s.levels().iter().map(|l| (l.width, l.height)).collect() };
    assert_eq!(dims(&given), dims(&local));
    for (l, &(w, h)) in dims(&local).iter().enumerate() {
        let a = local.read_region(l, 0, 0, w as u32, h as u32);
        let b = given.read_region(l, 0, 0, w as u32, h as u32);
        match (a, b) {
            (Ok(a), Ok(b)) => assert_eq!(a.data, b.data, "level {l}"),
            (Err(_), Err(_)) => {}
            (a, b) => panic!("level {l}: {:?} and {:?}", a.err(), b.err()),
        }
    }
}

/// Explicit VR little endian, uncompressed: 2 x 2 frames of 4 x 4 in an 8 x 8 matrix.
fn native_dcm() -> Dcm {
    Dcm::new(EXPLICIT)
}

#[fixture]
fn native() -> Dcm {
    native_dcm()
}

/// Full tilings of the three encodings read every pixel, whole or across tile edges.
#[rstest]
#[case::explicit_native(EXPLICIT, Bot::Empty)]
#[case::rle_walked(RLE, Bot::Empty)]
#[case::rle_offset_table(RLE, Bot::Right)]
fn full_tilings_read_every_pixel(#[case] ts: &'static str, #[case] bot: Bot) {
    let d = Dcm {
        bot,
        ..Dcm::new(ts)
    };
    let (slide, _s) = open_one("full", &d);
    assert_eq!(slide.dimensions(), (8, 8));
    assert_eq!(
        (slide.levels()[0].tile_width, slide.levels()[0].tile_height),
        (4, 4)
    );
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
    let img = slide.read_region(0, 3, 3, 2, 2).unwrap();
    check(&img, 3, 3, |x, y| full_px(x, y, 8, 8));
}

/// A total matrix of 7 x 6 in 4 x 4 frames: the frames' pixels past the matrix are not shown,
/// whatever the region (exact edge, one past, straddling, far away).
#[rstest]
#[case::whole(0, 0, 7, 6)]
#[case::last_pixel(6, 5, 1, 1)]
#[case::one_past(7, 6, 1, 1)]
#[case::straddling_the_origin(-2, -2, 4, 4)]
#[case::straddling_the_far_corner(5, 4, 4, 4)]
#[case::all_four_frames(3, 3, 2, 2)]
#[case::far_away(i64::MAX - 8, i64::MAX - 8, 4, 4)]
#[case::far_negative(i64::MIN, i64::MIN, 4, 4)]
fn regions_at_the_edges_of_a_cropped_matrix(
    mut native: Dcm,
    #[case] x: i64,
    #[case] y: i64,
    #[case] w: u32,
    #[case] h: u32,
) {
    native.total = (7, 6);
    let (slide, _s) = open_one("edges", &native);
    assert_eq!(slide.dimensions(), (7, 6));
    let img = slide.read_region(0, x, y, w, h).unwrap();
    assert_eq!((img.width, img.height), (w, h));
    check(&img, x, y, |x, y| full_px(x, y, 7, 6));
}

/// Implicit VR little endian: NumberOfFrames is an IS string, "4 " (two bytes like a US) for
/// 2 x 2 frames of 4 x 4, or one character padded to "1 " for one frame of 8 x 8.
#[rstest]
#[case::four_frames((4, 4), 4)]
#[case::one_frame((8, 8), 1)]
fn implicit_vr_frame_count_is_a_string(#[case] tile: (u32, u32), #[case] frames: usize) {
    let d = Dcm {
        tile,
        frames,
        ..Dcm::new(IMPLICIT)
    };
    let (slide, _s) = open_one("implicit", &d);
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    let (tw, th) = (i64::from(tile.0), i64::from(tile.1));
    check(&img, 0, 0, |x, y| {
        let f = (y / th * (8 / tw) + x / tw) as usize;
        px(f, (x % tw) as u32, (y % th) as u32)
    });
}

/// Element values of odd length (not padded, as some writers leave them) are read by their
/// length: the elements after them are found.
#[test]
fn odd_length_values_do_not_shift_the_elements_after_them() {
    let d = native_dcm();
    // a private odd-length LO element, written by hand (`put` pads)
    let mut raw = Vec::new();
    raw.extend_from_slice(&0x0009u16.to_le_bytes());
    raw.extend_from_slice(&0x0010u16.to_le_bytes());
    raw.extend_from_slice(b"LO");
    raw.extend_from_slice(&3u16.to_le_bytes());
    raw.extend_from_slice(b"abc");
    let bytes = d.bytes();
    // after the meta group, before ImageType (0008,0008)
    let at = bytes
        .windows(4)
        .position(|w| w == [0x08, 0x00, 0x08, 0x00])
        .unwrap();
    let bytes = [&bytes[..at], &raw, &bytes[at..]].concat();
    let s = series("odd", &[("a.dcm", bytes)]);
    let slide = Slide::open(s.first.as_path()).unwrap();
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
}

/// A sparse tiling whose second frame claims a position one tile past the last column (9,
/// 1-based, of an 8-pixel-wide level) or row: that frame is outside the level and is not shown,
/// nor counted as data; above all a column past the end is not wrapped to the first tile of the
/// next row.
#[rstest]
#[case::past_the_last_column((9, 1))]
#[case::past_the_last_row((1, 9))]
#[case::past_both((9, 9))]
fn sparse_positions_past_the_level_are_ignored(#[case] past: (i32, i32)) {
    let d = Dcm {
        frames: 2,
        positions: Some(vec![(1, 1), past]),
        ..native_dcm()
    };
    let (slide, _s) = open_one("sparse-past", &d);
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| {
        if x < 4 && y < 4 {
            px(0, x as u32, y as u32)
        } else {
            BG
        }
    });
    assert_eq!(
        slide.data_regions(0).unwrap(),
        [Region {
            x: 0,
            y: 0,
            width: 4,
            height: 4
        }]
    );
}

/// Positions not on the tile grid (off by one pixel), at 0 (positions are 1-based) or negative
/// are ignored; two frames at one position: the first is shown.
#[rstest]
#[case::off_grid((2, 1))]
#[case::zero((0, 0))]
#[case::negative((-3, 1))]
#[case::i32_min((i32::MIN, i32::MIN))]
fn sparse_positions_off_the_grid_are_ignored(#[case] bad: (i32, i32)) {
    let d = Dcm {
        frames: 3,
        positions: Some(vec![(5, 5), bad, (5, 5)]),
        ..native_dcm()
    };
    let (slide, _s) = open_one("sparse-off", &d);
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| {
        if x >= 4 && y >= 4 {
            px(0, (x - 4) as u32, (y - 4) as u32)
        } else {
            BG
        }
    });
}

/// More positions than frames: the extra item names a frame the file does not have. The tiles
/// of real frames read; the region holding the missing frame fails cleanly.
#[test]
fn sparse_positions_beyond_the_frame_count_do_not_break_other_tiles() {
    let d = Dcm {
        frames: 2,
        positions: Some(vec![(1, 1), (5, 1), (1, 5)]),
        ..native_dcm()
    };
    let (slide, _s) = open_one("sparse-extra", &d);
    let top = slide.read_region(0, 0, 0, 8, 4).unwrap();
    check(&top, 0, 0, |x, y| full_px(x, y, 8, 8));
    let e = slide.read_region(0, 0, 4, 8, 4).unwrap_err();
    assert_eq!(inner(&e).to_string(), "corrupt file: frame 2");
    // the good tiles again, after the failure
    let top = slide.read_region(0, 0, 0, 8, 4).unwrap();
    check(&top, 0, 0, |x, y| full_px(x, y, 8, 8));
}

/// A Basic Offset Table whose entries are out of order (2nd and 3rd swapped, as a buggy writer
/// would): offsets that do not increase are ignored and the frames are found by walking the
/// fragments, as the reader does for a missing table.
#[test]
fn a_basic_offset_table_out_of_order_is_ignored() {
    let d = Dcm::new(RLE);
    let len = 8 + d.encoded_frames()[0].len() as u32;
    let d = Dcm {
        bot: Bot::Given(vec![0, 2 * len, len, 3 * len]),
        ..d
    };
    let (slide, _s) = open_one("bot-swapped", &d);
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
}

/// A Basic Offset Table that increases but whose last entry points past the file: ignored,
/// the frames are found by walking the fragments.
#[test]
fn a_basic_offset_table_past_the_file_is_ignored() {
    let d = Dcm::new(RLE);
    let len = 8 + d.encoded_frames()[0].len() as u32;
    let d = Dcm {
        bot: Bot::Given(vec![0, len, 2 * len, 1 << 20]),
        ..d
    };
    let (slide, _s) = open_one("bot-past", &d);
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
}

/// One Basic Offset Table entry off by two bytes (still increasing): its frame fails to decode,
/// cleanly, every time; the other frames read before and after, from several threads at once.
#[test]
fn one_wrong_offset_fails_its_tile_only() {
    let d = Dcm::new(RLE);
    let len = 8 + d.encoded_frames()[0].len() as u32;
    let d = Dcm {
        bot: Bot::Given(vec![0, len, 2 * len + 2, 3 * len]),
        ..d
    };
    let (slide, _s) = open_one("bot-off", &d);
    let good = |slide: &Slide| {
        for (x, y) in [(0, 0), (4, 0), (4, 4)] {
            let img = slide.read_region(0, x, y, 4, 4).unwrap();
            check(&img, x, y, |x, y| full_px(x, y, 8, 8));
        }
    };
    good(&slide);
    let bad = |slide: &Slide| {
        let e = slide.read_region(0, 0, 4, 4, 4).unwrap_err();
        let e = inner(&e);
        assert!(matches!(e, Error::Decode { .. }), "{e}");
        assert!(e.to_string().contains("segments, 3 expected"), "{e}");
    };
    for _ in 0..2 {
        bad(&slide);
    }
    std::thread::scope(|sc| {
        for k in 0..8 {
            let slide = &slide;
            sc.spawn(move || {
                if k % 2 == 0 {
                    bad(slide);
                } else {
                    good(slide);
                }
            });
        }
    });
    good(&slide);
}

/// An Extended Offset Table (increasing) whose last offset overflows when added to the pixel
/// data position: the table is ignored, as one pointing past the file, and every frame is found
/// by its item header.
#[test]
fn an_extended_offset_past_u64_is_ignored() {
    let d = Dcm::new(RLE);
    let len = 8 + d.encoded_frames()[0].len() as u64;
    let eot: Vec<u8> = [0, len, 2 * len, u64::MAX - 4]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let d = Dcm {
        extra: vec![(t(0x7fe0, 1), V::B(*b"OV", eot))],
        ..d
    };
    let (slide, _s) = open_one("eot-overflow", &d);
    let img = slide.read_region(0, 0, 0, 8, 4).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
    let img = slide.read_region(0, 0, 4, 8, 4).unwrap();
    check(&img, 0, 4, |x, y| full_px(x, y, 8, 8));
}

/// Native pixel data declared two frames long in a file of four, followed by trailing padding:
/// frames 2 and 3 are not in the pixel data; they fail, not read from the padding.
#[test]
fn native_frames_past_the_pixel_data_are_not_read_from_what_follows() {
    let mut d = native_dcm();
    let frame = 4 * 4 * 3;
    d.native_len = Some(2 * frame);
    // Data Set Trailing Padding (FFFC,FFFC), OB, two frames of 0x77
    d.trailing
        .extend_from_slice(&[0xfc, 0xff, 0xfc, 0xff, b'O', b'B', 0, 0]);
    d.trailing
        .extend_from_slice(&(2 * frame + 64).to_le_bytes());
    d.trailing.extend(vec![0x77; 2 * frame as usize + 64]);
    let (slide, _s) = open_one("native-short", &d);
    let top = slide.read_region(0, 0, 0, 8, 4).unwrap();
    check(&top, 0, 0, |x, y| full_px(x, y, 8, 8));
    for x in [0, 4] {
        let e = slide.read_region(0, x, 4, 4, 4).unwrap_err();
        assert_eq!(
            inner(&e).to_string(),
            "corrupt file: DICOM: short native frame"
        );
    }
}

/// Native pixel data ending in the middle of frame 2 (two and a half frames long): frames 0
/// and 1 read; frame 2 (cut) and frame 3 (past the element) fail cleanly, not read from the
/// rest of the file.
#[test]
fn native_pixel_data_ending_in_a_frame() {
    let mut d = native_dcm();
    let frame = 4 * 4 * 3;
    d.native_len = Some(2 * frame + frame / 2);
    d.trailing.extend(vec![0x77; 2 * frame as usize]);
    let (slide, _s) = open_one("native-half", &d);
    let top = slide.read_region(0, 0, 0, 8, 4).unwrap();
    check(&top, 0, 0, |x, y| full_px(x, y, 8, 8));
    for x in [0, 4] {
        let e = slide.read_region(0, x, 4, 4, 4).unwrap_err();
        assert_eq!(
            inner(&e).to_string(),
            "corrupt file: DICOM: short native frame"
        );
    }
}

/// A native file cut in its last frame: that frame is a clean error, every time, and the other
/// frames read before and after it.
#[test]
fn a_truncated_native_file_fails_its_last_frame_only() {
    let d = native_dcm();
    let mut bytes = d.bytes();
    bytes.truncate(bytes.len() - 10);
    let s = series("native-cut", &[("a.dcm", bytes)]);
    let slide = Slide::open(s.first.as_path()).unwrap();
    let img = slide.read_region(0, 0, 0, 8, 4).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
    for _ in 0..2 {
        let e = slide.read_region(0, 4, 4, 4, 4).unwrap_err();
        let e = inner(&e);
        assert!(matches!(e, Error::Corrupt { .. }), "{e}");
        assert!(e.to_string().contains("outside blob 0 of 686 bytes"), "{e}");
    }
    let img = slide.read_region(0, 0, 4, 4, 4).unwrap();
    check(&img, 0, 4, |x, y| full_px(x, y, 8, 8));
}

/// Nested sequences: 16 levels are read, 17 refused (the parser recurses).
#[rstest]
#[case::sixteen(16, true)]
#[case::seventeen(17, false)]
#[case::thousand(1000, false)]
fn nested_sequences_are_bounded(#[case] depth: usize, #[case] opens: bool) {
    // (0040,0275) Request Attributes Sequence nested in itself, explicit VR, undefined lengths
    let mut nest = Vec::new();
    for _ in 0..depth {
        nest.extend_from_slice(&[0x40, 0x00, 0x75, 0x02, b'S', b'Q', 0, 0]);
        nest.extend_from_slice(&UNDEFINED.to_le_bytes());
        nest.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0]);
        nest.extend_from_slice(&UNDEFINED.to_le_bytes());
    }
    for _ in 0..depth {
        nest.extend_from_slice(&[0xfe, 0xff, 0x0d, 0xe0, 0, 0, 0, 0]);
        nest.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
    }
    let bytes = native_dcm().bytes();
    let at = bytes
        .windows(4)
        .position(|w| w == [0x48, 0x00, 0x06, 0x00])
        .unwrap();
    let bytes = [&bytes[..at], &nest, &bytes[at..]].concat();
    let s = series("nest", &[("a.dcm", bytes)]);
    match Slide::open(s.first.as_path()) {
        Ok(slide) => {
            assert!(opens, "{depth} levels opened");
            let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
            check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
        }
        Err(e) => {
            assert!(!opens, "{depth} levels: {e}");
            assert!(matches!(e, Error::Corrupt { .. }), "{e}");
            assert!(e.to_string().contains("nested too deep"), "{e}");
        }
    }
}

/// Malformed datasets fail to open with a clean error naming what is wrong.
#[rstest]
// an OB element of undefined length that is not pixel data
#[case::undefined_length(&[0x09, 0x00, 0x10, 0x00, b'O', b'B', 0, 0, 0xff, 0xff, 0xff, 0xff], "undefined length")]
// an item tag where a sequence item is expected: a delimiter of the wrong kind
#[case::sequence_without_items(&[0x40, 0x00, 0x75, 0x02, b'S', b'Q', 0, 0, 0xff, 0xff, 0xff, 0xff, 0x08, 0x00, 0x08, 0x00, 0, 0, 0, 0], "in a sequence")]
// a value longer than the file
#[case::value_past_the_end(&[0x09, 0x00, 0x10, 0x00, b'O', b'B', 0, 0, 0x00, 0x00, 0x00, 0x7f], "truncated at")]
fn malformed_elements_are_refused(#[case] raw: &[u8], #[case] what: &str) {
    let bytes = native_dcm().bytes();
    let at = bytes
        .windows(4)
        .position(|w| w == [0x48, 0x00, 0x06, 0x00])
        .unwrap();
    let bytes = [&bytes[..at], raw, &bytes[at..]].concat();
    let s = series("malformed", &[("a.dcm", bytes)]);
    let e = open_err(&s.first);
    assert!(matches!(e, Error::Corrupt { .. }), "{e}");
    assert!(e.to_string().contains(what), "{e}");
}

/// Header values that size the index or the image are checked at open.
#[rstest]
#[case::zero_columns(Dcm { tile: (0, 4), ..native_dcm() }, "empty image")]
#[case::zero_total(Dcm { total: (0, 8), ..native_dcm() }, "empty image")]
#[case::frames_past_the_file(Dcm { declared: Some("100000".into()), ..native_dcm() }, "frames in")]
#[case::matrix_too_large(Dcm { total: (u32::MAX, 8), ..native_dcm() }, "total pixel matrix")]
fn header_sizes_are_checked_at_open(#[case] d: Dcm, #[case] what: &str) {
    let s = series("sizes", &[("a.dcm", d.bytes())]);
    let e = open_err(&s.first);
    assert!(matches!(e, Error::Corrupt { .. }), "{e}");
    assert!(e.to_string().contains(what), "{e}");
}

/// No `DICM` at byte 128 (no preamble): not a DICOM file, whatever follows.
#[test]
fn no_preamble_is_not_dicom() {
    let bytes = native_dcm().bytes();
    let s = series("nopreamble", &[("a.dcm", bytes[128..].to_vec())]);
    let e = open_err(&s.first);
    assert!(matches!(e, Error::UnknownFormat { .. }), "{e}");
}

/// A label claiming a 2^31 x 2^31 matrix (one 4 x 4 frame): refused when read, before its
/// canvas is allocated; the pyramid reads.
#[test]
fn a_huge_label_fails_alone() {
    let level = native_dcm();
    let label = Dcm {
        flavor: "LABEL",
        sop: "1.2.3.4.5.9".into(),
        total: (1 << 31, 1 << 31),
        frames: 1,
        ..native_dcm()
    };
    let s = series(
        "label",
        &[("a.dcm", level.bytes()), ("label.dcm", label.bytes())],
    );
    let slide = Slide::open(s.first.as_path()).unwrap();
    assert_eq!(slide.associated_images(), ["label"]);
    let e = slide.read_associated_image("label").unwrap_err();
    assert!(
        matches!(e, Error::Corrupt { .. } | Error::LimitExceeded { .. }),
        "{e}"
    );
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
}

/// A series of a good level 0, a level 1 whose pixel data is cut, a file of garbage after a
/// DICM preamble, a file of another series, an empty file: the slide opens with its two levels
/// whichever file is opened; level 1 fails cleanly, level 0 reads before and after.
#[rstest]
#[case::by_level_0("a.dcm")]
#[case::by_level_1("b.dcm")]
fn one_bad_file_of_a_series_fails_alone(#[case] open: &str) {
    let l0 = Dcm::new(RLE);
    let l1 = Dcm {
        sop: "1.2.3.4.5.2".into(),
        total: (4, 4),
        frames: 1,
        first: 7,
        ..Dcm::new(RLE)
    };
    let mut cut = l1.bytes();
    cut.truncate(cut.len() - 30);
    let mut garbage = vec![0u8; 128];
    garbage.extend_from_slice(b"DICM");
    garbage.extend(std::iter::repeat_n(0xa5, 300));
    // of another size than the series' levels, so that joined it would
    // be a level of its own
    let other = Dcm {
        series: "9.9.9",
        sop: "9.9.9.1".into(),
        total: (16, 16),
        frames: 16,
        ..Dcm::new(RLE)
    };
    let s = series(
        "cascade",
        &[
            ("a.dcm", l0.bytes()),
            ("b.dcm", cut),
            ("c.dcm", garbage),
            ("d.dcm", other.bytes()),
            ("e.dcm", Vec::new()),
        ],
    );
    let slide = Slide::open(s.dir.0.join(open)).unwrap();
    let dims: Vec<_> = slide.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(dims, [(8, 8), (4, 4)]);
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
    for _ in 0..2 {
        let e = slide.read_region(1, 0, 0, 4, 4).unwrap_err();
        assert!(matches!(inner(&e), Error::Corrupt { .. }), "{e}");
    }
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
    // the same files given by the application (a directory of its own, as in WebAssembly)
    same_through_dir(&s.dir.0, &s.dir.0.join(open));
}

/// Part `n` (1-based) of a concatenation: `frames` frames from frame `offset` of the level.
fn part(n: u16, offset: u32, frames: usize, ts: &'static str) -> Dcm {
    Dcm {
        sop: format!("1.2.3.4.5.{}", 10 + n),
        frames,
        first: offset as usize,
        extra: vec![
            (t(0x20, 0x9161), s(b"UI", "1.2.3.4.5.99")),
            (t(0x20, 0x9162), us(n)),
            (t(0x20, 0x9228), ul(offset)),
        ],
        ..Dcm::new(ts)
    }
}

/// A level split in a concatenation of two files (frames 0-1 and 2-3), whichever is listed or
/// opened first; parts that overlap (frames 0-2 and 1-3): the first part's frame is shown.
#[rstest]
#[case::split(part(1, 0, 2, RLE), part(2, 2, 2, EXPLICIT), "a.dcm")]
#[case::split_opened_by_part_2(part(1, 0, 2, RLE), part(2, 2, 2, EXPLICIT), "b.dcm")]
#[case::overlapping(part(1, 0, 3, EXPLICIT), part(2, 1, 3, RLE), "a.dcm")]
fn concatenations_join_their_parts(#[case] a: Dcm, #[case] b: Dcm, #[case] open: &str) {
    let s = series("concat", &[("a.dcm", a.bytes()), ("b.dcm", b.bytes())]);
    let slide = Slide::open(s.dir.0.join(open)).unwrap();
    assert_eq!(slide.levels().len(), 1);
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
    assert_eq!(slide.data_regions(0).unwrap().len(), 1);
    // the same files given by the application, by a file and as a directory
    same_through_dir(&s.dir.0, &s.dir.0.join(open));
    same_through_dir(&s.dir.0, &s.dir.0);
}

/// The parts of a concatenation, and how many the files say it has
/// (InConcatenationTotalNumber).
fn part_of(n: u16, total: u16, offset: u32, frames: usize) -> Dcm {
    let mut d = part(n, offset, frames, EXPLICIT);
    d.extra.push((t(0x20, 0x9163), us(total)));
    d
}

/// A concatenation of which a part is missing fails the open and says what is missing, whether
/// the slide is opened by a file or by its directory: its tiles would read as background.
#[rstest]
#[case::the_last(vec![part(1, 0, 2, EXPLICIT)], "no part holds frame 2 of 4")]
#[case::the_first(vec![part(2, 2, 2, EXPLICIT)], "part 1 is missing")]
#[case::the_middle(
    vec![part(1, 0, 1, EXPLICIT), part(3, 3, 1, EXPLICIT)],
    "part 2 is missing"
)]
#[case::a_hole_in_the_frames(
    vec![part(1, 0, 1, EXPLICIT), part(2, 2, 2, EXPLICIT)],
    "no part holds frame 1 of 4"
)]
#[case::fewer_than_the_total(
    vec![part_of(1, 3, 0, 2), part_of(2, 3, 2, 2)],
    "2 of its 3 parts"
)]
#[case::a_sparse_part_alone(
    vec![Dcm { positions: Some(vec![(1, 1)]), ..part_of(1, 2, 0, 1) }],
    "1 of its 2 parts"
)]
fn an_incomplete_concatenation_fails_the_open(#[case] parts: Vec<Dcm>, #[case] what: &str) {
    let names = ["a.dcm", "b.dcm"];
    let files: Vec<_> = names
        .into_iter()
        .zip(parts.iter().map(Dcm::bytes))
        .collect();
    let s = series("concat-cut", &files);
    for open in [&s.first, &s.dir.0] {
        let e = open_err(open);
        assert!(matches!(e, Error::Corrupt { .. }), "{e}");
        assert_eq!(
            e.to_string(),
            format!("corrupt file: DICOM: the 8x8 level is an incomplete concatenation: {what}")
        );
    }
}

/// A sparse concatenation with every part present opens, the tiles it does not hold being
/// background.
#[test]
fn a_sparse_concatenation_may_lack_tiles() {
    let sparse = |d: Dcm, at| Dcm {
        positions: Some(vec![at]),
        ..d
    };
    let a = sparse(part_of(1, 2, 0, 1), (1, 1));
    let b = sparse(part_of(2, 2, 1, 1), (5, 5));
    let s = series(
        "concat-sparse",
        &[("a.dcm", a.bytes()), ("b.dcm", b.bytes())],
    );
    let slide = Slide::open(s.first.as_path()).unwrap();
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| match (x / 4, y / 4) {
        (0, 0) => px(0, x as u32, y as u32),
        (1, 1) => px(1, (x - 4) as u32, (y - 4) as u32),
        _ => BG,
    });
}

/// The positions of every sparse part come in one round: a cold read of a tile the last of ten
/// parts holds, of files that are not mapped, fits `plan_rounds` (8); so do the data regions.
#[test]
fn a_cold_read_of_many_sparse_parts_fits_plan_rounds() {
    let names: Vec<String> = (0..10).map(|i| format!("{i}.dcm")).collect();
    let files: Vec<_> = (0..10u16)
        .map(|i| {
            let d = Dcm {
                positions: Some(vec![if i == 9 { (5, 5) } else { (1, 1) }]),
                ..part_of(i + 1, 10, u32::from(i), 1)
            };
            (names[usize::from(i)].as_str(), d.bytes())
        })
        .collect();
    let s = series("concat-many", &files);
    let opened = || {
        engine()
            .open_with(
                s.first.as_path(),
                crate::OpenOptions::default().with_mmap(false),
            )
            .unwrap()
    };
    let img = Slide(opened()).read_region(0, 4, 4, 4, 4).unwrap();
    check(&img, 0, 0, |x, y| px(9, x as u32, y as u32));
    assert_eq!(opened().data_regions(0).unwrap().len(), 2);
}

/// A read of 65,536 tiles of a level in 600 sparse parts of one frame, files that are not
/// mapped: each part is asked for once, not once a tile (39 million times, a GiB).
#[cfg(all(target_os = "linux", not(lamelle_asan)))]
#[test]
fn the_parts_of_a_read_are_asked_for_once() {
    let names: Vec<String> = (0..600).map(|i| format!("{i:03}.dcm")).collect();
    let files: Vec<_> = (0..600u16)
        .map(|i| {
            let d = Dcm {
                total: (1024, 1024),
                positions: Some(vec![(
                    1 + 4 * i32::from(i % 256),
                    1 + 4 * i32::from(i / 256),
                )]),
                ..part_of(i + 1, 600, u32::from(i), 1)
            };
            (names[usize::from(i)].as_str(), d.bytes())
        })
        .collect();
    let s = series("concat-parts", &files);
    let slide = Slide(
        engine()
            .open_with(
                s.first.as_path(),
                crate::OpenOptions::default().with_mmap(false),
            )
            .unwrap(),
    );
    let before = peak_mib();
    let img = slide.read_region(0, 0, 0, 1024, 1024).unwrap();
    let grew = peak_mib().saturating_sub(before);
    assert_eq!(at(&img, 1023, 1023), BG);
    assert_eq!(at(&img, 4, 0), px(1, 0, 0));
    assert!(grew < 300, "{grew} MiB");
}

/// A tile that a full part and a sparse part hold, and one that only the sparse part holds, in
/// a read of more tiles than either has frames and in reads of one tile: the first part's.
#[test]
fn a_tile_of_several_parts_is_the_first_ones() {
    let a = part_of(1, 2, 0, 2);
    let b = Dcm {
        positions: Some(vec![(5, 1), (1, 5)]),
        ..part_of(2, 2, 2, 2)
    };
    let s = series(
        "concat-mixed",
        &[("a.dcm", a.bytes()), ("b.dcm", b.bytes())],
    );
    let slide = Slide::open(s.first.as_path()).unwrap();
    let want = |x: i64, y: i64| match (x / 4, y / 4) {
        (0, 0) => px(0, x as u32, y as u32),
        (1, 0) => px(1, (x - 4) as u32, y as u32),
        (0, 1) => px(3, x as u32, (y - 4) as u32),
        _ => BG,
    };
    check(&slide.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, want);
    for (x, y) in [(0, 0), (4, 0), (0, 4), (4, 4)] {
        check(&slide.read_region(0, x, y, 4, 4).unwrap(), x, y, want);
    }
}

/// Two concatenations of one size are two images, never mixed: the level is the one of the file
/// opened, or, by the directory, the first listed.
#[rstest]
#[case::by_a_part_of_the_first("a.dcm", 0)]
#[case::by_a_part_of_the_second("d.dcm", 4)]
#[case::by_the_directory("", 0)]
fn concatenations_are_not_mixed(#[case] open: &str, #[case] first: usize) {
    // the other image: its frames are pictures 4 to 7, and its part 1 holds one more frame
    let other = |n: u16, offset: u32, frames| {
        let mut d = part(n, offset, frames, EXPLICIT);
        d.sop = format!("1.2.3.4.5.{}", 20 + n);
        d.first = 4 + offset as usize;
        d.extra[0].1 = s(b"UI", "1.2.3.4.5.98");
        d
    };
    let s = series(
        "concat-two",
        &[
            ("a.dcm", part(1, 0, 2, EXPLICIT).bytes()),
            ("b.dcm", part(2, 2, 2, EXPLICIT).bytes()),
            ("c.dcm", other(1, 0, 3).bytes()),
            ("d.dcm", other(2, 3, 1).bytes()),
        ],
    );
    let slide = Slide::open(s.dir.0.join(open)).unwrap();
    assert_eq!(slide.levels().len(), 1);
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| {
        let frame = first + (y / 4 * 2 + x / 4) as usize;
        px(frame, (x % 4) as u32, (y % 4) as u32)
    });
}

/// An instance that is a whole level on its own is read rather than a concatenation of the same
/// size, even opened by the concatenation's first part.
#[rstest]
#[case::by_the_part("a.dcm")]
#[case::by_the_instance("b.dcm")]
#[case::by_the_directory("")]
fn a_whole_instance_is_read_rather_than_parts(#[case] open: &str) {
    let s = series(
        "concat-whole",
        &[
            ("a.dcm", part(1, 0, 2, EXPLICIT).bytes()),
            ("b.dcm", instance(4, 1).bytes()),
        ],
    );
    let slide = Slide::open(s.dir.0.join(open)).unwrap();
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| {
        let frame = 4 + (y / 4 * 2 + x / 4) as usize;
        px(frame, (x % 4) as u32, (y % 4) as u32)
    });
}

/// Per-frame groups of VR UN, as a writer that does not know the tag leaves them: a sequence in
/// implicit VR little endian, of undefined or defined length. The frames are at their positions.
#[rstest]
#[case::undefined_length(true)]
#[case::defined_length(false)]
fn per_frame_groups_of_unknown_vr_are_read(#[case] undefined: bool) {
    let positions = [(5, 5), (1, 1)].map(|(c, r)| {
        let at = vec![(t(0x48, 0x21e), sl(c)), (t(0x48, 0x21f), sl(r))];
        vec![(t(0x48, 0x21a), V::Seq(vec![at]))]
    });
    let mut implicit = Vec::new();
    put(
        &mut implicit,
        true,
        t(0x5200, 0x9230),
        &V::Seq(positions.to_vec()),
    );
    // after the tag and the length: the items, then the end of the sequence (8 bytes)
    let items = &implicit[8..];
    let (len, items) = if undefined {
        (UNDEFINED, items)
    } else {
        let items = &items[..items.len() - 8];
        (items.len() as u32, items)
    };
    let groups = [&implicit[..4], b"UN\0\0", &len.to_le_bytes(), items].concat();
    let d = Dcm {
        frames: 2,
        // the later element of a tag is kept
        extra: vec![(t(0x20, 0x9311), s(b"CS", "TILED_SPARSE"))],
        ..native_dcm()
    };
    let bytes = d.bytes();
    let at = bytes
        .windows(4)
        .position(|w| w == [0xe0, 0x7f, 0x10, 0x00])
        .unwrap();
    let bytes = [&bytes[..at], &groups, &bytes[at..]].concat();
    let s = series("per-frame-un", &[("a.dcm", bytes)]);
    let slide = Slide::open(s.first.as_path()).unwrap();
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| match (x / 4, y / 4) {
        (1, 1) => px(0, (x - 4) as u32, (y - 4) as u32),
        (0, 0) => px(1, x as u32, y as u32),
        _ => BG,
    });
}

/// A file cut in or after its last frame, its offset table whole: the frames before the cut are
/// read, the frame that is cut fails alone.
#[rstest]
#[case::the_delimiter_only(8, true)]
#[case::in_the_last_frame(20, false)]
fn a_file_cut_in_its_last_frame_reads_the_others(#[case] cut: usize, #[case] last: bool) {
    let mut bytes = Dcm {
        bot: Bot::Right,
        ..Dcm::new(RLE)
    }
    .bytes();
    bytes.truncate(bytes.len() - cut);
    let s = series("cut-last", &[("a.dcm", bytes)]);
    let slide = Slide::open(s.first.as_path()).unwrap();
    for (x, y) in [(0, 0), (4, 0), (0, 4)] {
        let img = slide.read_region(0, x, y, 4, 4).unwrap();
        check(&img, x, y, |x, y| full_px(x, y, 8, 8));
    }
    match slide.read_region(0, 4, 4, 4, 4) {
        Ok(img) => {
            assert!(last, "the cut frame was read");
            check(&img, 4, 4, |x, y| full_px(x, y, 8, 8));
        }
        Err(e) => assert!(!last, "{e}"),
    }
}

/// A concatenation part whose frames are another size (8 x 8 for a level of 4 x 4 tiles): its
/// frames are kept to their cell; they never paint over the other part's tiles.
#[test]
fn a_concatenation_part_of_another_frame_size_stays_in_its_cells() {
    let a = part(1, 0, 2, EXPLICIT);
    let b = Dcm {
        tile: (8, 8),
        ..part(2, 2, 2, EXPLICIT)
    };
    let s = series("concat-size", &[("a.dcm", a.bytes()), ("b.dcm", b.bytes())]);
    let slide = Slide::open(s.first.as_path()).unwrap();
    let top = slide.read_region(0, 0, 0, 8, 4).unwrap();
    check(&top, 0, 0, |x, y| full_px(x, y, 8, 8));
    // part 2's 8 x 8 frames: their top-left 4 x 4 in their cells (2 and 3)
    let img = slide.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
}

/// A directory whose files answer nothing at hand, and whose reads fail after the open (`on`
/// set): a broken network.
struct Broken {
    inner: MemDir,
    on: Arc<std::sync::atomic::AtomicBool>,
}

struct BrokenBlob {
    inner: Arc<dyn Blob>,
    on: Arc<std::sync::atomic::AtomicBool>,
}

impl Dir for Broken {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<Arc<dyn Blob>>> {
        Box::pin(async move {
            let inner = self.inner.open(path).await?;
            let b: Arc<dyn Blob> = Arc::new(BrokenBlob {
                inner,
                on: Arc::clone(&self.on),
            });
            Ok(b)
        })
    }

    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, crate::Result<Vec<Entry>>> {
        self.inner.list(path, max)
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<bool>> {
        self.inner.is_dir(path)
    }
}

impl Blob for BrokenBlob {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn version(&self) -> Option<Version> {
        self.inner.version()
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
        why: Access,
    ) -> BoxFut<'a, crate::Result<Vec<Bytes>>> {
        Box::pin(async move {
            if self.on.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Io(std::io::Error::other("the network is down")));
            }
            self.inner.get(ranges, why).await
        })
    }
}

/// A frame walk (no offset table) whose reads fail: the read fails with the storage's error,
/// not as a corrupt file (a broken network says nothing of the file).
#[test]
fn a_frame_walk_that_cannot_read_fails_as_storage() {
    let d = Dcm {
        tile: (256, 256),
        total: (256 * 4, 256 * 4),
        frames: 16,
        bot: Bot::Empty,
        ..Dcm::new(RLE)
    };
    let on = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dir = Broken {
        inner: MemDir::new().with("a.dcm", d.bytes()).unwrap(),
        on: Arc::clone(&on),
    };
    let s = Slide::open(Location::Dir(Arc::new(dir), "a.dcm".into())).unwrap();
    on.store(true, std::sync::atomic::Ordering::SeqCst);
    let e = s
        .read_region(0, 256 * 3 + 10, 256 * 3 + 10, 100, 100)
        .unwrap_err();
    assert!(matches!(inner(&e), Error::Io(_)), "{e}");
}

/// An ICC profile of the first optical path: inline (64 KiB at most) it is the slide's as it
/// is; larger, it stays in the file and is read when asked, at most `tag_bytes`.
#[rstest]
#[case::inline(1000, None, true)]
#[case::in_the_file(70_000, None, true)]
#[case::past_tag_bytes(70_000, Some(69_999), false)]
#[case::at_tag_bytes(70_000, Some(70_000), true)]
fn icc_profiles_are_bounded(
    #[case] len: usize,
    #[case] tag_bytes: Option<u64>,
    #[case] read: bool,
) {
    let profile: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    let d = Dcm {
        extra: vec![(
            t(0x48, 0x105),
            V::Seq(vec![vec![(t(0x28, 0x2000), V::B(*b"OB", profile.clone()))]]),
        )],
        ..native_dcm()
    };
    let s = series("icc", &[("a.dcm", d.bytes())]);
    let mut limits = crate::core::limits::Limits::default();
    if let Some(n) = tag_bytes {
        limits.tag_bytes = ByteSize::bytes(n);
    }
    let slide = engine()
        .open_with(
            s.first.as_path(),
            crate::OpenOptions::default().with_limits(limits),
        )
        .unwrap();
    match slide.icc_profile() {
        Ok(Some(b)) => assert!(read && b[..] == profile[..]),
        Err(Error::LimitExceeded { value, .. }) => assert!(!read && value == len as u64),
        other => panic!("{:?}", other.map(|b| b.map(|b| b.len()))),
    }
    // the pyramid reads whatever the profile
    let img = Slide(slide).read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
}

// --- whole files ---

mod deep {
    use super::*;
    use crate::formats::dicom::part10::{WSI_SOP_CLASS, long_vr, tags};

    /// An explicit VR little endian element.
    fn elem(tag: u32, vr: &[u8; 2], val: &[u8]) -> Vec<u8> {
        let mut v = val.to_vec();
        if v.len() % 2 == 1 {
            v.push(if vr == b"UI" || vr == b"OB" { 0 } else { b' ' });
        }
        let mut e = Vec::new();
        e.extend_from_slice(&((tag >> 16) as u16).to_le_bytes());
        e.extend_from_slice(&(tag as u16).to_le_bytes());
        e.extend_from_slice(vr);
        if long_vr(*vr) {
            e.extend_from_slice(&[0, 0]);
            e.extend_from_slice(&(v.len() as u32).to_le_bytes());
        } else {
            e.extend_from_slice(&(v.len() as u16).to_le_bytes());
        }
        e.extend_from_slice(&v);
        e
    }

    fn us(tag: u32, v: u16) -> Vec<u8> {
        elem(tag, b"US", &v.to_le_bytes())
    }

    /// A one-file WSI series: 2 x 2 frames of `t` x `t` pixels, native (`frames` = the
    /// concatenated samples) or encapsulated (one stream per frame).
    struct Dcm<'a> {
        ts: &'a str,
        photometric: &'a str,
        comps: u16,
        allocated: u16,
        stored: u16,
        signed: bool,
        t: u32,
    }

    impl Dcm<'_> {
        fn bytes(&self, native: Option<&[u8]>, frames: &[Vec<u8>]) -> Vec<u8> {
            let mut f = vec![0u8; 128];
            f.extend_from_slice(b"DICM");
            f.extend(elem(tags::SOP_CLASS_META, b"UI", WSI_SOP_CLASS.as_bytes()));
            f.extend(elem(tags::TRANSFER_SYNTAX, b"UI", self.ts.as_bytes()));
            f.extend(elem(
                tags::IMAGE_TYPE,
                b"CS",
                b"ORIGINAL\\PRIMARY\\VOLUME\\NONE",
            ));
            f.extend(elem(tags::SOP_INSTANCE, b"UI", b"1.2.3.4"));
            f.extend(elem(tags::SERIES_UID, b"UI", b"1.2.3"));
            f.extend(elem(tags::DIM_ORG, b"CS", b"TILED_FULL"));
            f.extend(us(tags::SAMPLES, self.comps));
            f.extend(elem(tags::PHOTOMETRIC, b"CS", self.photometric.as_bytes()));
            if self.comps == 3 {
                f.extend(us(tags::PLANAR, 0));
            }
            f.extend(elem(tags::FRAMES, b"IS", b"4"));
            f.extend(us(tags::ROWS, self.t as u16));
            f.extend(us(tags::COLUMNS, self.t as u16));
            f.extend(us(tags::BITS_ALLOCATED, self.allocated));
            f.extend(us(tags::BITS_STORED, self.stored));
            f.extend(us(tags::PIXEL_REPRESENTATION, u16::from(self.signed)));
            f.extend(elem(
                tags::TOTAL_COLUMNS,
                b"UL",
                &(2 * self.t).to_le_bytes(),
            ));
            f.extend(elem(tags::TOTAL_ROWS, b"UL", &(2 * self.t).to_le_bytes()));
            if let Some(n) = native {
                f.extend(elem(tags::PIXEL_DATA, b"OW", n));
            } else {
                f.extend_from_slice(&[0xe0, 0x7f, 0x10, 0x00, b'O', b'B', 0, 0]);
                f.extend_from_slice(&UNDEFINED.to_le_bytes());
                f.extend(elem(tags::ITEM, b"UN", &[]).drain(..4));
                f.extend_from_slice(&0u32.to_le_bytes());
                for fr in frames {
                    let mut fr = fr.clone();
                    if fr.len() % 2 == 1 {
                        fr.push(0);
                    }
                    f.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0]);
                    f.extend_from_slice(&(fr.len() as u32).to_le_bytes());
                    f.extend_from_slice(&fr);
                }
                f.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
            }
            f
        }

        /// Opens the file and reads the whole level.
        fn read(&self, native: Option<&[u8]>, frames: &[Vec<u8>]) -> crate::Result<Vec<u8>> {
            read_file(self.bytes(native, frames), None, 2 * self.t)
        }
    }

    /// Opens `bytes` as a file (`sparse`: made that long, without blocks) and reads the whole
    /// `side` x `side` level.
    fn read_file(bytes: Vec<u8>, sparse: Option<u64>, side: u32) -> crate::Result<Vec<u8>> {
        let dir = TempDir::new("dicom-deep");
        let p = dir.0.join("a.dcm");
        std::fs::write(&p, bytes).unwrap();
        if let Some(n) = sparse {
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_len(n).unwrap();
        }
        Slide::open(p.as_path()).and_then(|s| s.read_region(0, 0, 0, side, side).map(|i| i.data))
    }

    /// `bytes` with an element (tag, VR, value or declared length) inserted before the pixel
    /// data.
    fn with_element(bytes: Vec<u8>, tag: u32, vr: &[u8; 2], val: &[u8], len: u32) -> Vec<u8> {
        let at = bytes
            .windows(4)
            .rposition(|w| w == [0xe0, 0x7f, 0x10, 0x00])
            .unwrap();
        let mut e = Vec::new();
        e.extend_from_slice(&((tag >> 16) as u16).to_le_bytes());
        e.extend_from_slice(&(tag as u16).to_le_bytes());
        e.extend_from_slice(vr);
        e.extend_from_slice(&[0, 0]);
        e.extend_from_slice(&len.to_le_bytes());
        e.extend_from_slice(val);
        [&bytes[..at], &e, &bytes[at..]].concat()
    }

    /// An extended offset table the file's length allows only because the file is sparse is
    /// refused before it is read (it comes before the frame count is checked).
    #[test]
    fn extended_offset_tables_are_bounded_on_sparse_files() {
        let d = Dcm {
            ts: "1.2.840.10008.1.2.1",
            photometric: "MONOCHROME2",
            comps: 1,
            allocated: 8,
            stored: 8,
            signed: false,
            t: T,
        };
        let raw = vec![0u8; (4 * T * T) as usize];
        let f = with_element(
            d.bytes(Some(&raw), &[]),
            tags::EXTENDED_OFFSETS,
            b"OV",
            &[],
            0xffff_fff0,
        );
        let e = read_file(f, Some(1 << 34), 2 * T)
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("extended offset table"), "{e}");
    }

    /// Pixel (x, y) of the level as RGB `comps`-sample values of `bits` bits.
    fn sample(x: u32, y: u32, c: u32, bits: u32) -> u16 {
        (((x * 7 + y * 13 + c * 1000) * 37) % (1 << bits)) as u16
    }

    /// The level's samples, frame by frame (row-major tiles), `comps` per pixel.
    fn frames_of(t: u32, comps: u32, bits: u32) -> Vec<Vec<u16>> {
        (0..4)
            .map(|i| {
                let (tx, ty) = (i % 2 * t, i / 2 * t);
                (0..t * t)
                    .flat_map(|p| (0..comps).map(move |c| sample(tx + p % t, ty + p / t, c, bits)))
                    .collect()
            })
            .collect()
    }

    /// The level as 8-bit RGB: samples shifted down by `shift`.
    fn expected(t: u32, comps: u32, bits: u32, shift: u32) -> Vec<u8> {
        let side = 2 * t;
        (0..side * side)
            .flat_map(|p| {
                let (x, y) = (p % side, p / side);
                (0..3).map(move |c| (sample(x, y, c.min(comps - 1), bits) >> shift) as u8)
            })
            .collect()
    }

    const T: u32 = 16;

    #[test]
    fn native_16_bit_frames_keep_bits_stored() {
        // RGB, 12 bits stored, the 4 bits above them set: masked off
        let d = Dcm {
            ts: "1.2.840.10008.1.2.1",
            photometric: "RGB",
            comps: 3,
            allocated: 16,
            stored: 12,
            signed: false,
            t: T,
        };
        let raw: Vec<u8> = frames_of(T, 3, 12)
            .concat()
            .iter()
            .flat_map(|v| (v | 0xf000).to_le_bytes())
            .collect();
        assert_eq!(d.read(Some(&raw), &[]).unwrap(), expected(T, 3, 12, 4));
        // grey, 16 bits
        let d = Dcm {
            photometric: "MONOCHROME2",
            comps: 1,
            stored: 16,
            ..d
        };
        let raw: Vec<u8> = frames_of(T, 1, 16)
            .concat()
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(d.read(Some(&raw), &[]).unwrap(), expected(T, 1, 16, 8));
        // 8-bit grey
        let d = Dcm {
            allocated: 8,
            stored: 8,
            ..d
        };
        let raw: Vec<u8> = frames_of(T, 1, 8)
            .concat()
            .iter()
            .map(|&v| v as u8)
            .collect();
        assert_eq!(d.read(Some(&raw), &[]).unwrap(), expected(T, 1, 8, 0));
    }

    #[test]
    fn unsupported_samples_are_refused() {
        let ok = Dcm {
            ts: "1.2.840.10008.1.2.1",
            photometric: "RGB",
            comps: 3,
            allocated: 16,
            stored: 16,
            signed: false,
            t: T,
        };
        let raw = vec![0u8; (4 * T * T * 3 * 2) as usize];
        assert!(ok.read(Some(&raw), &[]).is_ok());
        for d in [
            Dcm { signed: true, ..ok },
            Dcm {
                allocated: 32,
                ..ok
            },
            Dcm { stored: 17, ..ok },
            Dcm { comps: 1, ..ok },
            Dcm { comps: 4, ..ok },
            Dcm {
                ts: "1.2.840.10008.1.2.4.90",
                ..ok
            },
            Dcm {
                ts: "1.2.840.10008.1.2.5",
                ..ok
            },
            Dcm {
                photometric: "MONOCHROME1",
                comps: 1,
                ..ok
            },
        ] {
            assert!(
                matches!(d.read(Some(&raw), &[]), Err(Error::Unsupported { .. })),
                "{} {} {}/{} signed {}",
                d.ts,
                d.photometric,
                d.allocated,
                d.stored,
                d.signed
            );
        }
    }

    /// A walk over `items` empty items, the one frame of a file: the frame is found (and fails
    /// to decode, an empty RLE stream); past the cap on fragments (2^16 for one frame) the walk
    /// is refused.
    #[rstest]
    #[case::hundred(100, true)]
    #[case::past_the_cap(70_000, false)]
    fn a_fragment_walk_stops_at_its_cap(#[case] items: usize, #[case] found: bool) {
        let d = super::Dcm {
            frames: 1,
            total: (4, 4),
            ..super::Dcm::new(RLE)
        };
        let mut b = d.bytes();
        // after the pixel data header (12 bytes) and its empty offset table (8)
        let at = b
            .windows(4)
            .rposition(|w| w == [0xe0, 0x7f, 0x10, 0x00])
            .unwrap();
        b.truncate(at + 20);
        b.extend([0xfe, 0xff, 0x00, 0xe0, 0, 0, 0, 0].repeat(items));
        b.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
        let e = read_file(b, None, 4).err().unwrap();
        let e = inner(&e).to_string();
        if found {
            assert!(e.contains("segments"), "{e}");
        } else {
            assert!(e.contains("over 65536 fragments"), "{e}");
        }
    }
}

// --- against the golden tables, from files and from a store ---

/// The files of `d` in a new store in memory on `engine`; the location of `key`.
#[cfg(feature = "object-store")]
fn in_store(engine: &Engine, d: &Path, key: &str) -> Location {
    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    use crate::core::task::block_on;

    let mem = Arc::new(InMemory::new());
    for f in std::fs::read_dir(d).unwrap() {
        let f = f.unwrap();
        let name = f.file_name().into_string().unwrap();
        let bytes = std::fs::read(f.path()).unwrap();
        block_on(mem.put(&ObjPath::from(format!("s/{name}").as_str()), bytes.into())).unwrap();
    }
    let store: Arc<dyn ObjectStore> = mem;
    let host = format!("mem://dcm-{}", d.file_name().unwrap().to_str().unwrap());
    let host = host.replace(['_', '.'], "-").to_lowercase();
    engine.remotes().with_client(&host, store).unwrap();
    if key.is_empty() {
        return Location::Url(format!("{host}/s"));
    }
    Location::Url(format!("{host}/s/{key}"))
}

/// Every level, its geometry, the properties, the associated images, the data regions and
/// windows of every level, cold and warm, equal to the recorded answers: opened at `open` (a
/// file of `dir`, or `dir` itself, key `key` in a store), with `opts`.
fn same_as_recorded(dir: &Path, open: &Path, key: &str, opts: crate::OpenOptions) {
    golden_summary!("dicom", open);
    let gold = golden!("dicom", open).unwrap();
    let e = engine();
    let opened = vec![(
        "file",
        e.open_with(open, opts.clone().with_mmap(true)).unwrap(),
    )];
    let pread = engine();
    let mut opened = opened;
    opened.push((
        "pread",
        pread
            .open_with(open, opts.clone().with_mmap(false))
            .unwrap(),
    ));
    #[cfg(feature = "object-store")]
    {
        let e = engine();
        let loc = in_store(&e, dir, key);
        opened.push(("store", e.open_with(loc, opts).unwrap()));
    }
    #[cfg(not(feature = "object-store"))]
    let _ = (dir, key);
    for (how, s) in opened {
        let geo = |l: &[crate::Level]| -> Vec<_> {
            l.iter()
                .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
                .collect()
        };
        let want: Vec<_> = gold
            .levels()
            .iter()
            .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
            .collect();
        assert_eq!(geo(s.levels()), want, "{how} {}", open.display());
        assert_eq!(s.properties(), gold.properties(), "{how}");
        let names: Vec<String> = s.associated().iter().map(|a| a.name.clone()).collect();
        assert_eq!(names, gold.associated_images(), "{how}");
        for n in &names {
            assert_eq!(
                s.read_associated(n).unwrap().as_bytes(),
                gold.read_associated_image(n).unwrap().data,
                "{how} {n}"
            );
        }
        assert_eq!(
            s.icc_profile().unwrap().map(|b| b.to_vec()),
            gold.icc_profile().unwrap(),
            "{how} icc"
        );
        for pass in ["cold", "warm"] {
            for (l, &(w, h, ..)) in want.iter().enumerate() {
                let got: Vec<_> = s
                    .data_regions(l)
                    .unwrap()
                    .iter()
                    .map(|r| (r.x, r.y, r.width, r.height))
                    .collect();
                let exp: Vec<_> = gold
                    .data_regions(l)
                    .unwrap()
                    .iter()
                    .map(|r| (r.x, r.y, r.width, r.height))
                    .collect();
                assert_eq!(got, exp, "{how} regions of level {l}");
                let (w, h) = (w as i64, h as i64);
                for (x, y, rw, rh) in [
                    (w - 2, h - 2, 5, 5),
                    (0, 0, w.min(2048) as u32, h.min(2048) as u32),
                    (-3, -5, 20, 30),
                    (w / 2 - 3, h / 2 - 7, 9, 17),
                ] {
                    let got = s.read(crate::ReadRequest::at_level(l, x, y, rw, rh));
                    let want = gold.read_region(l, x, y, rw, rh);
                    match (got, want) {
                        (Ok(g), Ok(o)) => assert!(
                            g.as_bytes() == o.data,
                            "{how} {pass} level {l} window {x},{y} {rw}x{rh}"
                        ),
                        (Err(_), Err(_)) => {}
                        (g, o) => panic!(
                            "{how} {pass} level {l} window {x},{y}: {:?} against {:?}",
                            g.err(),
                            o.err()
                        ),
                    }
                }
            }
        }
    }
}

/// The synthetic series of the test kit's corpus read as recorded, opened by a
/// file and as a directory.
#[test]
fn dicom_reads_as_recorded() {
    let mut n = 0;
    for s in lamelle_testkit::corpus::synthetic() {
        if !s.name.starts_with("dicom") && !s.name.ends_with("dicom") {
            continue;
        }
        let dir = TempDir::new(&format!("dcm-golden-{}", s.name));
        let open = s.write_to(&dir.0).unwrap();
        golden_summary!("dicom", &open);
        let Ok(_) = golden!("dicom", &open) else {
            continue;
        };
        // the files of the slide, flat in its directory
        let flat = if open.is_dir() {
            open.clone()
        } else {
            open.parent().unwrap().to_path_buf()
        };
        let key = if open.is_dir() {
            String::new()
        } else {
            open.file_name().unwrap().to_str().unwrap().to_string()
        };
        same_as_recorded(&flat, &open, &key, crate::OpenOptions::default());
        n += 1;
    }
    assert!(n >= 5, "{n} series");
}

/// A level of RLE frames without an offset table, its pixel data 20 MiB long: with
/// `tile_table_bytes` of 8 MiB (pieces of 4 MiB) and `plan_rounds` 1, the walk over the
/// fragments reaches the last frame cold through pread and a store (each round moves forward,
/// none is charged), and the metadata cache holds the frame index, not the pixel data.
#[test]
fn a_long_walk_is_read_in_bounded_pieces() {
    let d = Dcm {
        tile: (256, 256),
        total: (256 * 10, 256 * 10),
        frames: 100,
        bot: Bot::Empty,
        ..Dcm::new(RLE)
    };
    let dir = TempDir::new("dcm-long-walk");
    let bytes = d.bytes();
    assert!(bytes.len() > 18 << 20, "{} bytes", bytes.len());
    std::fs::write(dir.0.join("a.dcm"), &bytes).unwrap();
    let limits = crate::core::limits::Limits {
        plan_rounds: 1,
        tile_table_bytes: ByteSize::mib(8),
        ..Default::default()
    };
    let opts = crate::OpenOptions::default().with_limits(limits);
    golden_summary!("dicom", dir.0.join("a.dcm"));
    let gold = golden!("dicom", dir.0.join("a.dcm")).unwrap();
    let mut opened = Vec::new();
    let e = engine();
    let s = e
        .open_with(dir.0.join("a.dcm"), opts.clone().with_mmap(false))
        .unwrap();
    opened.push(("pread", e, s));
    #[cfg(feature = "object-store")]
    {
        let e = engine();
        let loc = in_store(&e, &dir.0, "a.dcm");
        let s = e.open_with(loc, opts).unwrap();
        opened.push(("store", e, s));
    }
    for (how, e, s) in opened {
        for (x, y) in [(2560 - 40, 2560 - 40), (0, 0), (1280, 1280)] {
            let got = s
                .read(crate::ReadRequest::at_level(0, x, y, 32, 32))
                .unwrap();
            let want = gold.read_region(0, x, y, 32, 32).unwrap().data;
            assert!(got.as_bytes() == want, "{how} window {x},{y}");
        }
        let (held, _) = e.core().meta().usage();
        assert!(held < 1 << 20, "{how}: {held} bytes in the metadata cache");
    }
}

/// A directory whose files note each view they hand out at once (`try_get`).
struct Counted {
    inner: MemDir,
    views: Arc<Mutex<Vec<Range<u64>>>>,
}

struct CountedBlob {
    inner: Arc<dyn Blob>,
    views: Arc<Mutex<Vec<Range<u64>>>>,
}

impl Dir for Counted {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<Arc<dyn Blob>>> {
        Box::pin(async move {
            let inner = self.inner.open(path).await?;
            let b: Arc<dyn Blob> = Arc::new(CountedBlob {
                inner,
                views: Arc::clone(&self.views),
            });
            Ok(b)
        })
    }

    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, crate::Result<Vec<Entry>>> {
        self.inner.list(path, max)
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<bool>> {
        self.inner.is_dir(path)
    }
}

impl Blob for CountedBlob {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn version(&self) -> Option<Version> {
        self.inner.version()
    }

    fn try_get(&self, r: Range<u64>) -> Option<Bytes> {
        self.views.lock().unwrap().push(r.clone());
        self.inner.try_get(r)
    }

    fn get<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
        why: Access,
    ) -> BoxFut<'a, crate::Result<Vec<Bytes>>> {
        self.inner.get(ranges, why)
    }
}

/// The walk over the fragments of a file without an offset table, from a blob that has its
/// bytes at hand (a map): the headers are read through windows of 64 KiB that follow one
/// another, about one view per 64 KiB of pixel data (not two per fragment: 8 000 views for
/// the small fragments), which a mapped file reads ahead of; a fragment longer than the
/// windows read through is jumped over, its bytes not viewed.
#[rstest]
#[case::small_fragments(1000, 4000)]
#[case::long_fragments(300 << 10, 20)]
fn a_walk_views_its_headers_through_windows(#[case] len: u32, #[case] items: usize) {
    const WINDOW: u64 = 64 << 10;
    let d = Dcm {
        frames: 1,
        total: (4, 4),
        ..Dcm::new(RLE)
    };
    let mut b = d.bytes();
    // after the pixel data header (12 bytes) and its empty offset table (8)
    let at = b
        .windows(4)
        .rposition(|w| w == [0xe0, 0x7f, 0x10, 0x00])
        .unwrap();
    b.truncate(at + 20);
    let first = b.len() as u64;
    let mut item = vec![0xfe, 0xff, 0x00, 0xe0];
    item.extend(len.to_le_bytes());
    item.resize(8 + len as usize, 7);
    for _ in 0..items {
        b.extend_from_slice(&item);
    }
    let walked = b.len() as u64 - first;
    b.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
    let views = Arc::new(Mutex::new(Vec::new()));
    let dir = Counted {
        inner: MemDir::new().with("a.dcm", b).unwrap(),
        views: Arc::clone(&views),
    };
    let s = Slide::open(Location::Dir(Arc::new(dir), "a.dcm".into())).unwrap();
    views.lock().unwrap().clear();
    // the frame is no RLE stream: the read fails once the walk found it
    assert!(s.read_region(0, 0, 0, 4, 4).is_err());
    // the views of the walk, not the frame's (all the fragments)
    let v: Vec<Range<u64>> = views
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.end - r.start <= 2 * WINDOW)
        .cloned()
        .collect();
    let bytes: u64 = v.iter().map(|r| r.end - r.start).sum();
    assert_eq!(
        v.first().map(|r| r.start),
        Some(first),
        "{:?}",
        &v[..v.len().min(4)]
    );
    if len < 1 << 10 {
        assert!(
            v.len() as u64 <= walked.div_ceil(WINDOW) + 2,
            "{} views for {walked} bytes",
            v.len()
        );
        for p in v.windows(2) {
            assert_eq!(
                p[1].start, p[0].end,
                "a gap between {:?} and {:?}",
                p[0], p[1]
            );
        }
    } else {
        assert!(
            v.len() <= items + 2,
            "{} views for {items} fragments",
            v.len()
        );
        assert!(bytes < walked / 2, "{bytes} bytes viewed of {walked}");
    }
}

// --- damaged files, failed steps ---

/// A series of a level 0 walked, a level 1 with an offset table, a sparse level 2 and a label.
fn small_series() -> Vec<(String, Vec<u8>)> {
    let l0 = Dcm::new(RLE);
    let l1 = Dcm {
        sop: "1.2.3.4.5.2".into(),
        total: (4, 4),
        frames: 1,
        bot: Bot::Right,
        ..Dcm::new(RLE)
    };
    let l2 = Dcm {
        sop: "1.2.3.4.5.3".into(),
        total: (2, 2),
        tile: (2, 2),
        frames: 1,
        positions: Some(vec![(1, 1)]),
        ..native_dcm()
    };
    let label = Dcm {
        flavor: "LABEL",
        sop: "1.2.3.4.5.9".into(),
        frames: 1,
        total: (4, 4),
        ..native_dcm()
    };
    vec![
        ("s/a.dcm".into(), l0.bytes()),
        ("s/b.dcm".into(), l1.bytes()),
        ("s/c.dcm".into(), l2.bytes()),
        ("s/label.dcm".into(), label.bytes()),
    ]
}

/// Damaged copies of a series (a few bytes changed in the first 4 KiB of one file, or one file
/// cut), opened by the series directory: an error or pixels, never a panic.
#[test]
fn damaged_dicom_fails_cleanly() {
    let files = small_series();
    let files: Vec<(&str, Vec<u8>)> = files.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    crate::formats::restart_damage::run(&files, "s", 1 << 12, 600, 0xd1c0_5eed);
}

/// Each open, listing and awaited read of the open failing in turn, by the directory and by a
/// file: an error or the series without that file, never a panic.
#[rstest]
#[case::directory("s")]
#[case::file("s/a.dcm")]
fn each_failed_step_of_an_open_is_an_error(#[case] open: &str) {
    let files = small_series();
    let files: Vec<(&str, Vec<u8>)> = files.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    let steps = crate::formats::restart_damage::fail_each_step(&files, open);
    assert!(steps >= 9, "{steps}");
}

/// The real series of the test data (`fmt/dcm0`, OpenSlide's 3DHISTECH-1: no offset tables,
/// every frame index walked), opened as a directory and by its largest file, mapped, with pread
/// and from a store: as recorded.
#[test]
#[ignore = "a real slide: LAMELLE_TEST_DATA with fmt/dcm0"]
fn real_dicom_reads_as_recorded() {
    let dir = lamelle_testkit::slides::slide("fmt/dcm0");
    same_as_recorded(&dir, &dir, "", crate::OpenOptions::default());
    let file = dir.join("3DHISTECH-1_000005.dcm");
    same_as_recorded(
        &dir,
        &file,
        "3DHISTECH-1_000005.dcm",
        crate::OpenOptions::default(),
    );
}

// --- long walks, damaged series and bounds ---

/// A level of `cols` x `rows` RLE frames of `tile` pixels, no offset table: its frames are
/// found by a walk over the items.
fn walked_level(tile: (u32, u32), cols: u32, rows: u32) -> Dcm {
    Dcm {
        tile,
        total: (tile.0 * cols, tile.1 * rows),
        frames: (cols * rows) as usize,
        bot: Bot::Empty,
        ..Dcm::new(RLE)
    }
}

/// The last tile of `d`'s level 0 read with pread through `engine` under `limits`, and as
/// recorded: the same pixels, or this slide's error.
fn far_tile_on_pread(
    d: &Dcm,
    name: &str,
    engine: &Engine,
    limits: crate::Limits,
) -> Result<(), String> {
    let dir = TempDir::new(name);
    let p = dir.0.join("a.dcm");
    std::fs::write(&p, d.bytes()).unwrap();
    golden_summary!("dicom", p.as_path());
    let gold = golden!("dicom", p.as_path()).unwrap();
    let (x, y) = (i64::from(d.total.0) - 40, i64::from(d.total.1) - 40);
    let want = gold.read_region(0, x, y, 32, 32).unwrap().data;
    let opts = crate::OpenOptions::default()
        .with_limits(limits)
        .with_mmap(false);
    let s = engine
        .open_with(p.as_path(), opts)
        .map_err(|e| e.to_string())?;
    let got = s
        .read(crate::ReadRequest::at_level(0, x, y, 32, 32))
        .map_err(|e| e.to_string())?;
    if got.as_bytes() == want {
        Ok(())
    } else {
        Err("other pixels".into())
    }
}

/// A walk over the fragments in a store reads the tiles' own bytes: its pieces are read through
/// the store's blocks and kept, so the tiles it walked past read without a request more (a
/// piece read exactly, as a long metadata read, would leave them to be fetched again).
#[cfg(feature = "object-store")]
#[test]
fn tiles_a_walk_went_past_read_from_its_blocks() {
    let d = walked_level((256, 256), 10, 10);
    let dir = TempDir::new("dcm-walk-blocks");
    std::fs::write(dir.0.join("a.dcm"), d.bytes()).unwrap();
    golden_summary!("dicom", dir.0.join("a.dcm"));
    let gold = golden!("dicom", dir.0.join("a.dcm")).unwrap();
    let e = engine();
    let loc = in_store(&e, &dir.0, "a.dcm");
    let s = e.open(loc).unwrap();
    let requests = || e.stats().store.unwrap().requests;
    // the last tile: the walk goes over the whole pixel data
    let got = s
        .read(crate::ReadRequest::at_level(
            0,
            2560 - 40,
            2560 - 40,
            32,
            32,
        ))
        .unwrap();
    let want = gold
        .read_region(0, 2560 - 40, 2560 - 40, 32, 32)
        .unwrap()
        .data;
    assert!(got.as_bytes() == want);
    let walked = requests();
    for (x, y) in [(0, 0), (1280, 1280), (300, 2300)] {
        let got = s
            .read(crate::ReadRequest::at_level(0, x, y, 32, 32))
            .unwrap();
        let want = gold.read_region(0, x, y, 32, 32).unwrap().data;
        assert!(got.as_bytes() == want, "{x},{y}");
    }
    assert_eq!(requests(), walked, "tiles the walk went past");
}

/// A walk over a local file read with positional reads (nothing at hand, nothing
/// keeps its blocks) asks for its pieces as they are; over any other blob (a store), in ranges
/// of 64 KiB at most, which a store reads through its blocks and keeps.
#[rstest]
fn walk_pieces_are_cut_for_a_store_only(#[values(true, false)] local: bool) {
    struct Pread {
        mem: crate::core::io::MemBlob,
        local: bool,
        asked: Mutex<Vec<Range<u64>>>,
    }
    impl Blob for Pread {
        fn len(&self) -> u64 {
            self.mem.len()
        }

        fn version(&self) -> Option<Version> {
            self.local.then(|| Version::Local {
                dev: 1,
                ino: 2,
                len: self.mem.len(),
                mtime: 0,
                ctime: 0,
            })
        }

        fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
            None
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            why: Access,
        ) -> BoxFut<'a, crate::Result<Vec<Bytes>>> {
            // the walk's pieces are metadata reads; the frames are tile reads
            if why == Access::Metadata {
                self.asked.lock().unwrap().extend(ranges.iter().cloned());
            }
            self.mem.get(ranges, why)
        }
    }
    let d = walked_level((256, 256), 10, 10);
    let blob = Arc::new(Pread {
        mem: crate::core::io::MemBlob::new(d.bytes()),
        local,
        asked: Mutex::default(),
    });
    let s = engine()
        .open(Location::Blob(Arc::clone(&blob) as Arc<dyn Blob>))
        .unwrap();
    blob.asked.lock().unwrap().clear();
    let far = s
        .read(crate::ReadRequest::at_level(
            0,
            2560 - 40,
            2560 - 40,
            32,
            32,
        ))
        .unwrap();
    let mapped = engine()
        .open(Location::Blob(Arc::new(crate::core::io::MemBlob::new(
            d.bytes(),
        ))))
        .unwrap();
    let want = mapped
        .read(crate::ReadRequest::at_level(
            0,
            2560 - 40,
            2560 - 40,
            32,
            32,
        ))
        .unwrap();
    assert!(far.as_bytes() == want.as_bytes());
    let asked = blob.asked.lock().unwrap().clone();
    let long = asked.iter().filter(|r| r.end - r.start > 64 << 10).count();
    assert_eq!(long > 0, local, "{asked:?}");
}

/// A walk read with pread whose kept stretches the metadata cache cannot
/// hold (a cache of 0 bytes, or one that evicts them) resumes from what its read kept: each
/// round fetches the next piece, and the far tile reads as recorded. A walk
/// that restarted from the pixel data each round would fail with a plan loop (a 23 MB level
/// in pieces of 4 MiB).
#[rstest]
#[case::no_cache(0)]
#[case::a_small_cache(64 << 10)]
#[case::a_large_cache(64 << 20)]
fn a_walk_resumes_without_the_metadata_cache(#[case] meta: u64) {
    let d = walked_level((200, 200), 16, 12);
    let e = Engine::builder()
        .threads(2)
        .metadata_cache(meta)
        .build()
        .unwrap();
    let limits = crate::Limits {
        tile_table_bytes: ByteSize::mib(8),
        ..Default::default()
    };
    assert_eq!(far_tile_on_pread(&d, "d1", &e, limits), Ok(()));
}

/// Items of 135,300 bytes end every 4 MiB piece of the walk 4 bytes into
/// an item's header; the next piece starts at that header, a few bytes before where the last
/// one ended. It still moves the walk forward: no round is charged, and the far tile of a
/// 21.6 MB level reads with one round allowed.
#[rstest]
#[case::one_round(1)]
#[case::two_rounds(2)]
fn pieces_that_end_inside_an_item_header_are_free_rounds(#[case] rounds: u64) {
    let d = walked_level((209, 214), 16, 10);
    let item = d.encoded_frames()[0].len() as u64 + 8;
    assert_eq!(item, 135_300);
    assert_eq!((4u64 << 20) % item, 4, "a piece ends 4 bytes into a header");
    let limits = crate::Limits {
        plan_rounds: rounds,
        tile_table_bytes: ByteSize::mib(8),
        ..Default::default()
    };
    assert_eq!(far_tile_on_pread(&d, "d2", &engine(), limits), Ok(()));
}

/// A directory in memory that counts the files it has open (each open from its start, then the
/// blob it gave until dropped) and the most at once, and fails the opens of the files named in
/// `fail` with that I/O error. An open waits once before it ends, as a store's does, so the
/// opens a caller starts together are open together. No descriptor is used: a test of many
/// files never runs out of real ones.
struct Tally {
    inner: MemDir,
    open: Arc<std::sync::atomic::AtomicUsize>,
    most: Arc<std::sync::atomic::AtomicUsize>,
    fail: Vec<Failure>,
    /// Files whose reads past their first 132 bytes (the sniff) fail with that I/O error.
    fail_reads: Vec<Failure>,
}

/// A file whose open fails, and its error.
type Failure = (&'static str, fn() -> std::io::Error);

struct TallyBlob {
    inner: Arc<dyn Blob>,
    _open: OpenFile,
    fail: Option<fn() -> std::io::Error>,
}

/// One file counted open by a [`Tally`] until dropped.
struct OpenFile(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for OpenFile {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Tally {
    fn new(inner: MemDir) -> Tally {
        Tally {
            inner,
            open: Arc::default(),
            most: Arc::default(),
            fail: Vec::new(),
            fail_reads: Vec::new(),
        }
    }

    fn open_now(&self) -> usize {
        self.open.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn most(&self) -> usize {
        self.most.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Dir for Tally {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<Arc<dyn Blob>>> {
        Box::pin(async move {
            let now = self.open.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            self.most
                .fetch_max(now, std::sync::atomic::Ordering::SeqCst);
            let open = OpenFile(Arc::clone(&self.open));
            let mut waited = false;
            std::future::poll_fn(|cx| {
                if waited {
                    return std::task::Poll::Ready(());
                }
                waited = true;
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            })
            .await;
            if let Some((_, error)) = self.fail.iter().find(|(n, _)| *n == path) {
                return Err(Error::Io(error()));
            }
            let inner = self.inner.open(path).await?;
            let fail = self
                .fail_reads
                .iter()
                .find(|(n, _)| *n == path)
                .map(|f| f.1);
            let b: Arc<dyn Blob> = Arc::new(TallyBlob {
                inner,
                _open: open,
                fail,
            });
            Ok(b)
        })
    }

    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, crate::Result<Vec<Entry>>> {
        self.inner.list(path, max)
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<bool>> {
        self.inner.is_dir(path)
    }
}

impl Blob for TallyBlob {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn version(&self) -> Option<Version> {
        self.inner.version()
    }

    fn try_get(&self, r: Range<u64>) -> Option<Bytes> {
        match self.fail {
            Some(_) => None,
            None => self.inner.try_get(r),
        }
    }

    fn get<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
        why: Access,
    ) -> BoxFut<'a, crate::Result<Vec<Bytes>>> {
        match self.fail {
            Some(error) if ranges.iter().any(|r| r.end > 132) => {
                Box::pin(std::future::ready(Err(Error::Io(error()))))
            }
            _ => self.inner.get(ranges, why),
        }
    }
}

/// A series of two levels (`s/m.dcm` 8 x 8, `s/z.dcm` 4 x 4), a file of another series and
/// `others` small files that are not DICOM, in memory.
fn crowded(others: usize) -> MemDir {
    let other = Dcm {
        series: "9.9.9",
        sop: "9.9.9.1".into(),
        total: (16, 16),
        frames: 16,
        ..native_dcm()
    };
    let mut dir = MemDir::new()
        .with(
            "s/m.dcm",
            Dcm {
                total: (8, 8),
                ..native_dcm()
            }
            .bytes(),
        )
        .unwrap()
        .with(
            "s/z.dcm",
            Dcm {
                sop: "1.2.3.4.5.2".into(),
                total: (4, 4),
                frames: 1,
                ..native_dcm()
            }
            .bytes(),
        )
        .unwrap()
        .with("s/other.dcm", other.bytes())
        .unwrap();
    for i in 0..others {
        dir = dir
            .with(&format!("s/n{i:04}.txt"), b"not DICOM".to_vec())
            .unwrap();
    }
    dir
}

/// A DICOM file opened by its path, or its series by the directory, in
/// a directory of 5,000 other files (more than `open_requests` allows reads): the slide opens
/// with its two levels, holds its two files and no other once open, and never has more than a
/// few dozen files open at once; dropped, it holds none.
#[rstest]
#[case::by_a_file("s/m.dcm")]
#[case::by_the_directory("s")]
fn a_slide_in_a_directory_of_many_files_holds_only_its_own(#[case] open: &str) {
    let dir = Arc::new(Tally::new(crowded(5000)));
    let s = engine()
        .open(Location::Dir(dir.clone(), open.into()))
        .unwrap();
    let dims: Vec<_> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(dims, [(8, 8), (4, 4)]);
    assert_eq!(dir.open_now(), 2, "files held by the open slide");
    // 32 sniffed at once, the main file and the series' files held meanwhile
    assert!(dir.most() <= 34, "{} files open at once", dir.most());
    for l in 0..2 {
        assert!(s.read(crate::ReadRequest::at_level(l, 0, 0, 4, 4)).is_ok());
    }
    drop(s);
    assert_eq!(dir.open_now(), 0);
}

/// A file of the series the storage cannot open (no file descriptor
/// left, a fault of the disk) fails the open; it must not open without that level. A file gone
/// since the listing, or refused, is skipped.
#[rstest]
#[case::no_descriptor_left(|| std::io::Error::from_raw_os_error(24), false)]
#[case::none_in_the_system(|| std::io::Error::from_raw_os_error(23), false)]
#[case::a_disk_fault(|| std::io::Error::other("a fault of the disk"), false)]
#[case::timed_out(|| std::io::Error::from(std::io::ErrorKind::TimedOut), false)]
#[case::gone(|| std::io::Error::from(std::io::ErrorKind::NotFound), true)]
#[case::refused(|| std::io::Error::from(std::io::ErrorKind::PermissionDenied), true)]
fn a_level_file_the_storage_cannot_open_fails_the_open(
    #[case] error: fn() -> std::io::Error,
    #[case] skipped: bool,
) {
    for open in ["s/m.dcm", "s"] {
        let mut dir = Tally::new(crowded(10));
        dir.fail.push(("s/z.dcm", error));
        match engine().open(Location::Dir(Arc::new(dir), open.into())) {
            Ok(s) => {
                assert!(skipped, "{open}: opened with {} levels", s.levels().len());
                assert_eq!(s.levels().len(), 1, "{open}");
            }
            Err(e) => {
                assert!(!skipped, "{open}: {e}");
                let want = error().kind();
                assert!(
                    matches!(inner(&e), Error::Io(io) if io.kind() == want),
                    "{open}: {e}"
                );
            }
        }
    }
}

/// Extended Offset Table Lengths of another count than the frames (one
/// short) are not used: a short table would be indexed
/// past its end. The frames are found from the offsets.
#[test]
fn extended_lengths_of_another_count_are_not_used() {
    let d = Dcm::new(RLE);
    let (mut offsets, mut lengths, mut at) = (Vec::new(), Vec::new(), 0u64);
    for f in d.encoded_frames() {
        offsets.push(at);
        lengths.push(f.len() as u64);
        at += 8 + f.len() as u64;
    }
    lengths.pop();
    let ov = |v: &[u64]| V::B(*b"OV", v.iter().flat_map(|x| x.to_le_bytes()).collect());
    let d = Dcm {
        extra: vec![(t(0x7fe0, 1), ov(&offsets)), (t(0x7fe0, 2), ov(&lengths))],
        ..d
    };
    let (s, dir) = open_one("eotl", &d);
    let img = s.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
    same_through_dir(&dir.dir.0, &dir.first);
}

/// A frame index over `tile_table_bytes` (16 bytes a frame) is refused
/// before it is built: the walk over the fragments reads nothing.
#[test]
fn a_frame_index_over_the_table_bytes_is_refused_before_its_walk() {
    // 4096 frames: an index of 65,600 bytes
    let d = walked_level((4, 4), 64, 64);
    let views = Arc::new(Mutex::new(Vec::new()));
    let dir = Counted {
        inner: MemDir::new().with("a.dcm", d.bytes()).unwrap(),
        views: Arc::clone(&views),
    };
    let limits = crate::Limits {
        tile_table_bytes: ByteSize::kib(64),
        ..Default::default()
    };
    let opts = crate::OpenOptions::default().with_limits(limits);
    let s = engine()
        .open_with(Location::Dir(Arc::new(dir), "a.dcm".into()), opts)
        .unwrap();
    views.lock().unwrap().clear();
    let e = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 4, 4))
        .unwrap_err();
    assert!(
        matches!(
            inner(&e),
            Error::LimitExceeded {
                limit: crate::core::error::Limit::TileTableBytes,
                ..
            }
        ),
        "{e}"
    );
    assert_eq!(views.lock().unwrap().len(), 0, "bytes viewed by the walk");
}

/// A read of the open past `read_bytes` (a window of 64 KiB of a local
/// file, with 32 KiB allowed) fails the open, on local files too.
#[test]
fn open_reads_are_within_read_bytes_on_local_files() {
    let d = walked_level((64, 64), 8, 8);
    assert!(d.bytes().len() > 64 << 10);
    let s = series("read-bytes", &[("a.dcm", d.bytes())]);
    let limits = crate::Limits {
        read_bytes: ByteSize::kib(32),
        ..Default::default()
    };
    for mmap in [true, false] {
        let opts = crate::OpenOptions::default()
            .with_limits(limits)
            .with_mmap(mmap);
        let e = engine().open_with(s.first.as_path(), opts).err().unwrap();
        assert!(
            matches!(
                inner(&e),
                Error::LimitExceeded {
                    limit: crate::core::error::Limit::ReadBytes,
                    ..
                }
            ),
            "mmap {mmap}: {e}"
        );
    }
}

/// A Basic Offset Table of 32-bit offsets wraps past 4 GiB of pixel
/// data: an offset smaller than the one before is 4 GiB further. A sparse file of 4.3 GB whose
/// third frame is past 4 GiB: the frame is read where the table says. Read as given, the table
/// would be refused and the walk would find four fragments (frame 1 is two) for three frames.
#[test]
fn a_basic_offset_table_wraps_past_4_gib() {
    use std::io::{Seek, SeekFrom, Write};
    let d = Dcm {
        tile: (4, 4),
        total: (12, 4),
        frames: 3,
        bot: Bot::Given(vec![0, 0xffff_0000, 0x100]),
        ..Dcm::new(RLE)
    };
    let mut b = d.bytes();
    let at = b
        .windows(4)
        .rposition(|w| w == [0xe0, 0x7f, 0x10, 0x00])
        .unwrap();
    // the pixel data header (12 bytes) and the offset table of three entries (8 + 12)
    b.truncate(at + 32);
    let first = b.len() as u64;
    let frames = d.encoded_frames();
    let item = |len: u32| [[0xfe, 0xff, 0x00, 0xe0], len.to_le_bytes()].concat();
    let dir = TempDir::new("bot-wrap");
    let p = dir.0.join("a.dcm");
    let mut f = std::fs::File::create(&p).unwrap();
    f.write_all(&b).unwrap();
    // frame 0: one item up to 0xffff_0000, its frame then holes
    f.write_all(&item(0xffff_0000 - 8)).unwrap();
    f.write_all(&frames[0]).unwrap();
    // frame 1: two items up to 0x1_0000_0100
    f.seek(SeekFrom::Start(first + 0xffff_0000)).unwrap();
    f.write_all(&item(8)).unwrap();
    f.write_all(&[0; 8]).unwrap();
    f.write_all(&item(0x1_0100 - 0x18)).unwrap();
    // frame 2, past 4 GiB
    f.seek(SeekFrom::Start(first + 0x1_0000_0100)).unwrap();
    f.write_all(&item(frames[2].len() as u32)).unwrap();
    f.write_all(&frames[2]).unwrap();
    f.write_all(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]).unwrap();
    drop(f);
    let s = Slide::open(p.as_path()).unwrap();
    let img = s.read_region(0, 8, 0, 4, 4).unwrap();
    check(&img, 8, 0, |x, y| px(2, (x - 8) as u32, y as u32));
}

/// A per-frame sequence of far more items than frames is parsed within
/// its budget (32 elements a frame, and 2^16): past it the positions fail as too many
/// elements, rather than fill memory.
#[test]
fn a_per_frame_sequence_far_longer_than_the_frames_is_refused() {
    let d = Dcm {
        positions: Some(vec![(1, 1); 30_000]),
        ..native_dcm()
    };
    let (s, _dir) = open_one("per-frame-bomb", &d);
    let e = s.read_region(0, 0, 0, 4, 4).unwrap_err();
    assert!(inner(&e).to_string().contains("too many elements"), "{e}");
}

/// The process's peak resident memory, MiB (Linux).
#[cfg(all(target_os = "linux", not(lamelle_asan)))]
fn peak_mib() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    let l = s.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    l.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() / 1024
}

/// 100,000 per-frame items, about 1 KiB each once parsed, are held one at a time: the read
/// that finds the frames grows by little more than the file. Not under AddressSanitizer, which
/// holds freed memory back.
#[cfg(all(target_os = "linux", not(lamelle_asan)))]
#[test]
fn per_frame_items_are_held_one_at_a_time() {
    let d = Dcm {
        positions: Some(vec![(1, 1); 100_000]),
        frames: 20_000,
        total: (80_000, 4),
        ..native_dcm()
    };
    let dir = MemDir::new().with("a.dcm", d.bytes()).unwrap();
    let s = Slide::open(Location::Dir(Arc::new(dir), "a.dcm".into())).unwrap();
    let before = peak_mib();
    let img = s.read_region(0, 0, 0, 4, 4).unwrap();
    let grew = peak_mib().saturating_sub(before);
    check(&img, 0, 0, |x, y| px(0, x as u32, y as u32));
    assert!(grew < 32, "{grew} MiB");
}

/// One per-frame item of 2^20 empty items, in a file whose frames allow the sequence more: an
/// item may hold what a dataset may, no more.
#[test]
fn a_per_frame_item_holds_no_more_than_a_dataset() {
    let nested = V::Seq(vec![vec![(
        t(8, 0x1115),
        V::Seq(vec![Vec::new(); 1 << 20]),
    )]]);
    let d = Dcm {
        frames: 40_000,
        total: (160_000, 4),
        extra: vec![
            (t(0x20, 0x9311), s(b"CS", "TILED_SPARSE")),
            (t(0x5200, 0x9230), nested),
        ],
        ..native_dcm()
    };
    // of defined length, so that the open does not walk it
    let mut b = d.bytes();
    let at = b
        .windows(6)
        .position(|w| w == [0x00, 0x52, 0x30, 0x92, b'S', b'Q'])
        .unwrap();
    let end = b
        .windows(4)
        .rposition(|w| w == [0xe0, 0x7f, 0x10, 0x00])
        .unwrap();
    let len = (end - at - 12) as u32;
    b[at + 8..at + 12].copy_from_slice(&len.to_le_bytes());
    let dir = MemDir::new().with("a.dcm", b).unwrap();
    let s = Slide::open(Location::Dir(Arc::new(dir), "a.dcm".into())).unwrap();
    let e = s.read_region(0, 0, 0, 4, 4).unwrap_err();
    assert!(inner(&e).to_string().contains("too many elements"), "{e}");
}

/// Four levels, each a file whose dataset holds 2^16 items of one element (1 MB of file, some
/// 35 MiB parsed): the elements of a file are dropped once it is read, not kept by the slide.
/// Not under AddressSanitizer, which holds freed memory back.
#[cfg(all(target_os = "linux", not(lamelle_asan)))]
#[test]
fn the_elements_of_the_files_are_not_kept() {
    let mut dir = MemDir::new();
    for i in 0..4u32 {
        let d = Dcm {
            sop: format!("1.2.3.4.5.{i}"),
            total: (8 << i, 8),
            frames: 2 << (i + 1),
            extra: vec![(
                t(8, 0x1115),
                V::Seq(vec![vec![(t(8, 0x60), us(1))]; 1 << 16]),
            )],
            ..native_dcm()
        };
        dir = dir.with(&format!("{i}.dcm"), d.bytes()).unwrap();
    }
    let before = peak_mib();
    let s = Slide::open(Location::Dir(Arc::new(dir), "0.dcm".into())).unwrap();
    let grew = peak_mib().saturating_sub(before);
    assert_eq!(s.levels().len(), 4);
    assert!(grew < 80, "{grew} MiB");
}

/// A concatenation part present twice under two names is one part:
/// read as recorded, and the slide holds its two files, not three.
#[test]
fn a_concatenation_part_listed_twice_is_one_part() {
    let (a, b) = (part(1, 0, 2, RLE), part(2, 2, 2, EXPLICIT));
    let dir = Arc::new(Tally::new(
        MemDir::new()
            .with("a.dcm", a.bytes())
            .unwrap()
            .with("b.dcm", b.bytes())
            .unwrap()
            .with("c.dcm", b.bytes())
            .unwrap(),
    ));
    let s = Slide(
        engine()
            .open(Location::Dir(dir.clone(), "a.dcm".into()))
            .unwrap(),
    );
    assert_eq!(s.levels().len(), 1);
    let img = s.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| full_px(x, y, 8, 8));
    assert_eq!(dir.open_now(), 2, "files held");
}

/// 300 instances of one size in the slide's series, not one
/// concatenation (the level is the first): the open holds at most the files it sniffs at once,
/// the main file and the instance chosen so far, not every file of the series until the levels
/// are chosen; it opens with the one level and then holds its one file.
#[test]
fn the_files_of_the_series_are_closed_as_they_are_found() {
    let mut dir = MemDir::new()
        .with(
            "s/m.dcm",
            Dcm {
                total: (8, 8),
                ..native_dcm()
            }
            .bytes(),
        )
        .unwrap();
    for i in 0..300 {
        dir = dir
            .with(
                &format!("s/c{i:04}.dcm"),
                Dcm {
                    sop: format!("1.2.3.4.5.{}", 100 + i),
                    total: (8, 8),
                    ..native_dcm()
                }
                .bytes(),
            )
            .unwrap();
    }
    let dir = Arc::new(Tally::new(dir));
    for open in ["s/m.dcm", "s"] {
        let s = engine()
            .open(Location::Dir(dir.clone(), open.into()))
            .unwrap();
        assert_eq!(s.levels().len(), 1, "{open}");
        assert_eq!(dir.open_now(), 1, "{open}: files held by the open slide");
        assert!(
            dir.most() <= 34,
            "{open}: {} files open at once",
            dir.most()
        );
        assert!(s.read(crate::ReadRequest::at_level(0, 0, 0, 8, 8)).is_ok());
        drop(s);
        assert_eq!(dir.open_now(), 0);
    }
}

/// A file of the series that opens and sniffs as DICOM but whose
/// parse fails on the storage (no descriptor left, a fault of the disk) fails the open; it
/// must not open without that level.
#[rstest]
#[case::no_descriptor_left(|| std::io::Error::from_raw_os_error(24))]
#[case::a_disk_fault(|| std::io::Error::other("a fault of the disk"))]
fn a_level_file_whose_parse_the_storage_fails_fails_the_open(
    #[case] error: fn() -> std::io::Error,
) {
    for open in ["s/m.dcm", "s"] {
        let mut dir = Tally::new(crowded(10));
        dir.fail_reads.push(("s/z.dcm", error));
        match engine().open(Location::Dir(Arc::new(dir), open.into())) {
            Ok(s) => panic!("{open}: opened with {} levels", s.levels().len()),
            Err(e) => {
                let want = error().kind();
                assert!(
                    matches!(inner(&e), Error::Io(io) if io.kind() == want),
                    "{open}: {e}"
                );
            }
        }
    }
}

/// An instance of the 8 x 8 level, not part of a concatenation: its frames from frame `first`
/// (another picture for another `first`), SOP instance `n`.
fn instance(first: usize, n: u16) -> Dcm {
    Dcm {
        sop: format!("1.2.3.4.5.{}", 30 + n),
        first,
        ..native_dcm()
    }
}

/// An associated image (`flavor`) of one 4 x 4 frame, `first`, SOP instance `n`.
fn associated(flavor: &'static str, first: usize, n: u16) -> Dcm {
    Dcm {
        flavor,
        sop: format!("1.2.3.4.5.{}", 60 + n),
        total: (4, 4),
        frames: 1,
        first,
        ..native_dcm()
    }
}

/// Instances of one size that are not one
/// concatenation are a level of one instance, the first in the order of the parts (the earliest
/// found of those first), and of each associated image's name the first found is kept: read as
/// recorded, opened by each file and as a directory, and the slide opened as
/// a directory holds `held` files (one per level and associated image), not the instances it
/// did not choose (opened by a file, it holds that file too).
#[rstest]
#[case::two_instances(vec![("a.dcm", instance(0, 1)), ("b.dcm", instance(4, 2))], 1)]
#[case::an_instance_then_a_concatenation_part(
    vec![("a.dcm", instance(0, 1)), ("b.dcm", part(2, 2, 2, EXPLICIT))],
    1
)]
#[case::a_concatenation_part_then_an_instance(
    vec![("a.dcm", part(2, 2, 2, EXPLICIT)), ("b.dcm", instance(4, 2))],
    1
)]
#[case::two_labels(
    vec![
        ("a.dcm", instance(0, 1)),
        ("b.dcm", associated("LABEL", 3, 1)),
        ("c.dcm", associated("LABEL", 5, 2)),
    ],
    2
)]
fn instances_of_one_size_are_chosen_as_recorded(
    #[case] files: Vec<(&'static str, Dcm)>,
    #[case] held: usize,
) {
    let bytes: Vec<(&str, Vec<u8>)> = files.iter().map(|(n, d)| (*n, d.bytes())).collect();
    let s = series("one-size", &bytes);
    let mut mem = MemDir::new();
    for (n, b) in &bytes {
        mem = mem.with(&format!("s/{n}"), b.clone()).unwrap();
    }
    let mem = Arc::new(Tally::new(mem));
    for (n, _) in &bytes {
        same_as_recorded(&s.dir.0, &s.dir.0.join(n), n, crate::OpenOptions::default());
    }
    same_as_recorded(&s.dir.0, &s.dir.0, "", crate::OpenOptions::default());
    let opens = bytes.iter().map(|(n, _)| format!("s/{n}"));
    for open in opens.chain(["s".to_string()]) {
        let slide = engine()
            .open(Location::Dir(mem.clone(), open.clone()))
            .unwrap();
        assert_eq!(slide.levels().len(), 1, "{open}");
        let now = mem.open_now();
        if open == "s" {
            assert_eq!(now, held, "{open}: files held");
        } else {
            assert!(now == held || now == held + 1, "{open}: {now} files held");
        }
        drop(slide);
    }
}
