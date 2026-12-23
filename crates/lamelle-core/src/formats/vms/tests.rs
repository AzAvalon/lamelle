//! The VMS and VMU drivers: edge cases of both (through [`Slide`], a thin adapter with
//! per-call methods), and slides of both read against the golden tables, from files and from a
//! store.

use crate::formats::stored::Stored;
use std::path::PathBuf;

use lamelle_testkit::{
    restart::jpeg,
    slides::{MACRO_JPEG, TempDir, ngr_bytes, ngr_pixel, ngr_sample, vmu_key},
};
use rstest::rstest;

use crate::{ByteSize, Error, api::Engine};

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
    fn open(p: &std::path::Path) -> crate::Result<Slide> {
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

    fn properties(&self) -> &std::collections::BTreeMap<String, String> {
        self.0.properties()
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

    fn flavor(&self) -> &str {
        self.0.info().flavor
    }
}

/// An engine of two decode threads.
fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

// --- VMS edge cases ---

const BG: [u8; 3] = [255, 255, 255];

/// Grey of MCU (x, y) of grid JPEG `j`.
fn grey(j: u32, x: u32, y: u32) -> u8 {
    (20 + j * 90 + x * 30 + y * 15) as u8
}

const MAP_GREY: u8 = 200;
/// MCU rows of a grid JPEG: past the 32 rows decoded as one block, so the second block's start
/// comes from the `.opt` (or a scan).
const ROWS: u32 = 34;
/// Level 0: two JPEGs of 2 x ROWS MCUs.
const H: i64 = 8 * ROWS as i64;

/// What a test changes.
#[derive(Clone, Default)]
struct Opts {
    /// Writes the `.opt` file (its records, when `Some`, replaced).
    opt: Option<Option<Vec<u64>>>,
    no_macro_file: bool,
    /// Extra or replaced key file lines.
    keys: Vec<(&'static str, &'static str)>,
    /// Applied to the bytes of grid JPEG 1.
    patch1: Option<fn(&mut Vec<u8>)>,
    /// Grid JPEG 1 replaced by these bytes.
    replace1: Option<Vec<u8>>,
    /// The macro file's bytes, when not [`MACRO_JPEG`].
    macro_jpeg: Option<Vec<u8>>,
}

/// Two JPEGs of 2 x ROWS MCUs side by side (level 0: 32 x H, segments of one MCU), an 8 x 8
/// map, the macro, the `.opt`.
fn write(name: &str, o: &Opts) -> (PathBuf, TempDir) {
    let dir = TempDir::new(&format!("vms-{name}"));
    let (j0, r0) = jpeg(2, ROWS, 1, |x, y| grey(0, x, y));
    let (mut j1, r1) = jpeg(2, ROWS, 1, |x, y| grey(1, x, y));
    if let Some(p) = o.patch1 {
        p(&mut j1);
    }
    if let Some(r) = &o.replace1 {
        j1 = r.clone();
    }
    let (map, _) = jpeg(1, 1, 1, |_, _| MAP_GREY);
    std::fs::write(dir.0.join("s.jpg"), j0).unwrap();
    std::fs::write(dir.0.join("s(1,0).jpg"), j1).unwrap();
    std::fs::write(dir.0.join("s_map.jpg"), map).unwrap();
    if !o.no_macro_file {
        let m = o.macro_jpeg.as_deref().unwrap_or(MACRO_JPEG);
        std::fs::write(dir.0.join("s_macro.jpg"), m).unwrap();
    }
    if let Some(recs) = &o.opt {
        let recs = recs.clone().unwrap_or_else(|| [r0, r1].concat());
        let opt: Vec<u8> = recs
            .iter()
            .flat_map(|&v| {
                let mut r = vec![0u8; 40];
                r[..8].copy_from_slice(&v.to_le_bytes());
                r
            })
            .collect();
        std::fs::write(dir.0.join("s.opt"), opt).unwrap();
    }
    let mut keys = vec![
        ("NoLayers", "1"),
        ("NoJpegColumns", "2"),
        ("NoJpegRows", "1"),
        ("ImageFile", "s.jpg"),
        ("ImageFile(1,0)", "s(1,0).jpg"),
        ("MapFile", "s_map.jpg"),
        ("MacroImage", "s_macro.jpg"),
        ("OptimisationFile", "s.opt"),
        ("PhysicalWidth", "16000"),
        ("PhysicalHeight", "136000"),
        ("SourceLens", "20"),
    ];
    for (k, v) in &o.keys {
        keys.retain(|(o, _)| o != k);
        keys.push((k, v));
    }
    let mut text = String::from("[Virtual Microscope Specimen]\r\n");
    for (k, v) in keys {
        if !v.is_empty() || k == "MapFile" {
            text.push_str(&format!("{k}={v}\r\n"));
        }
    }
    let p = dir.0.join("s.vms");
    std::fs::write(&p, text).unwrap();
    (p, dir)
}

fn at(img: &Image, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * img.width + x) * 3) as usize;
    img.data[i..i + 3].try_into().unwrap()
}

fn check(img: &Image, x: i64, y: i64, want: impl Fn(i64, i64) -> [u8; 3]) {
    for yy in 0..img.height {
        for xx in 0..img.width {
            let (lx, ly) = (x + i64::from(xx), y + i64::from(yy));
            assert_eq!(at(img, xx, yy), want(lx, ly), "pixel ({lx}, {ly})");
        }
    }
}

/// Level 0 (32 x H) at 1 / `d` (d = 1 or 2).
fn grid(d: i64) -> impl Fn(i64, i64) -> [u8; 3] {
    move |x, y| {
        let (w, h, m) = (32 / d, H / d, 8 / d);
        if !(0..w).contains(&x) || !(0..h).contains(&y) {
            return BG;
        }
        let j = x / (2 * m);
        let g = grey(j as u32, (x % (2 * m) / m) as u32, (y / m) as u32);
        [g; 3]
    }
}

fn map(side: i64) -> impl Fn(i64, i64) -> [u8; 3] {
    move |x, y| {
        if (0..side).contains(&x) && (0..side).contains(&y) {
            [MAP_GREY; 3]
        } else {
            BG
        }
    }
}

fn open_err(p: &std::path::Path) -> Error {
    match Slide::open(p) {
        Ok(_) => panic!("{} opened", p.display()),
        Err(e) => e,
    }
}

/// The levels: the grid at 1 and 1/2, the map (replacing the grid at the same width) at 1, 1/2,
/// 1/4, 1/8; every pixel of the grid levels and of the map, with and without the `.opt`.
#[rstest]
fn levels_and_pixels(#[values(false, true)] with_opt: bool) {
    let o = Opts {
        opt: with_opt.then_some(None),
        ..Default::default()
    };
    let (p, _d) = write("levels", &o);
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.flavor(), "hamamatsu");
    let dims: Vec<_> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    let h = H as u64;
    assert_eq!(dims, [(32, h), (16, h / 2), (8, 8), (4, 4), (2, 2), (1, 1)]);
    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "hamamatsu");
    assert_eq!(props["openslide.objective-power"], "20");
    assert_eq!(props["openslide.mpp-x"], "0.5");
    assert_eq!(props["openslide.mpp-y"], "0.5");
    check(
        &s.read_region(0, 0, 0, 32, H as u32).unwrap(),
        0,
        0,
        grid(1),
    );
    check(
        &s.read_region(1, 0, 0, 16, H as u32 / 2).unwrap(),
        0,
        0,
        grid(2),
    );
    check(&s.read_region(2, 0, 0, 8, 8).unwrap(), 0, 0, map(8));
    check(&s.read_region(3, -1, -1, 6, 6).unwrap(), -1, -1, map(4));
    assert_eq!(s.associated_images(), ["macro"]);
    let m = s.read_associated_image("macro").unwrap();
    assert_eq!((m.width, m.height), (24, 16));
}

/// Regions of level 0 across JPEGs, MCU rows, blocks and segments, at and past the edges; read
/// in an order that finds the second block of rows before the first.
#[rstest]
#[case::second_block_first(0, 256, 32, 16)]
#[case::across_blocks(4, 250, 20, 12)]
#[case::across_the_jpegs(12, 4, 8, 8)]
#[case::last_pixel(31, H - 1, 1, 1)]
#[case::one_past(32, H, 2, 2)]
#[case::straddling(-4, -4, 40, H as u32 + 8)]
#[case::far_away(i64::MAX - 3, 0, 3, 3)]
fn regions_across_jpegs_and_segments(
    #[values(false, true)] with_opt: bool,
    #[case] x: i64,
    #[case] y: i64,
    #[case] w: u32,
    #[case] h: u32,
) {
    let o = Opts {
        opt: with_opt.then_some(None),
        ..Default::default()
    };
    let (p, _d) = write("regions", &o);
    let s = Slide::open(&p).unwrap();
    check(&s.read_region(0, x, y, w, h).unwrap(), x, y, grid(1));
    check(
        &s.read_region(0, 0, 0, 32, H as u32).unwrap(),
        0,
        0,
        grid(1),
    );
}

/// Index of JPEG 1's MCU row 32 in the `.opt` records.
const J1_ROW32: usize = ROWS as usize + 32;

/// `.opt` records that lie: a row start not after a restart marker, past the end of the JPEG,
/// inside its header: the MCU row they name fails cleanly, every time while it is read from the
/// record, and reads once the rows above it are known. A row start of another row: found by
/// scanning. Never wrong pixels; the rows of the other JPEG read.
#[rstest]
#[case::not_after_a_marker(
    |r: &mut Vec<u64>| r[J1_ROW32] += 1,
    Some("corrupt file: VMS: restart marker not found at recorded position 546 of s(1,0).jpg")
)]
#[case::past_the_end(
    |r: &mut Vec<u64>| r[J1_ROW32] = 1 << 40,
    Some("corrupt file: VMS: recorded position 1099511627776 outside s(1,0).jpg")
)]
#[case::in_the_header(
    |r: &mut Vec<u64>| r[J1_ROW32] = 4,
    Some("corrupt file: VMS: recorded position 4 outside s(1,0).jpg")
)]
// a row start of another row (its restart marker has another number) or of a later segment of
// the row: not trusted, the row is found by scanning
#[case::another_row(|r: &mut Vec<u64>| r[J1_ROW32] = r[J1_ROW32 - 1], None)]
#[case::a_later_segment(|r: &mut Vec<u64>| r[J1_ROW32] = r[J1_ROW32 + 1], None)]
fn lying_opt_records(#[case] lie: fn(&mut Vec<u64>), #[case] fails: Option<&str>) {
    let (_, r0) = jpeg(2, ROWS, 1, |x, y| grey(0, x, y));
    let (_, r1) = jpeg(2, ROWS, 1, |x, y| grey(1, x, y));
    let mut recs = [r0, r1].concat();
    lie(&mut recs);
    let (p, d) = write(
        "opt",
        &Opts {
            opt: Some(Some(recs)),
            ..Default::default()
        },
    );
    let s = Slide::open(&p).unwrap();
    // JPEG 1's second block first, twice (its start from the lying record), then the rest
    for _ in 0..2 {
        match (s.read_region(0, 16, 256, 16, 16), fails) {
            (Ok(img), None) => check(&img, 16, 256, grid(1)),
            (Err(e), Some(what)) => {
                assert_eq!(e.to_string().replace(d.0.to_str().unwrap(), "<dir>"), what)
            }
            (Ok(_), Some(what)) => panic!("read, {what} expected"),
            (Err(e), None) => panic!("{e}"),
        }
    }
    check(
        &s.read_region(0, 0, 0, 16, H as u32).unwrap(),
        0,
        0,
        grid(1),
    );
    check(&s.read_region(0, 16, 0, 16, 256).unwrap(), 16, 0, grid(1));
    // once the rows above are read, the row starts where they end: the record is not asked
    check(
        &s.read_region(0, 16, 256, 16, 16).unwrap(),
        16,
        256,
        grid(1),
    );
}

/// An `.opt` shorter than the rows (OpenSlide stops using it there) or empty: rows are found by
/// scanning, pixels are right.
#[rstest]
#[case::short(Some(vec![0, 0, 0]))]
#[case::empty(Some(vec![]))]
fn short_opt_files(#[case] recs: Option<Vec<u64>>) {
    let (p, _d) = write(
        "shortopt",
        &Opts {
            opt: Some(recs),
            ..Default::default()
        },
    );
    let s = Slide::open(&p).unwrap();
    check(
        &s.read_region(0, 16, 256, 16, 16).unwrap(),
        16,
        256,
        grid(1),
    );
    check(
        &s.read_region(0, 0, 0, 32, H as u32).unwrap(),
        0,
        0,
        grid(1),
    );
}

/// A grid JPEG cut in its last MCU row: that row fails cleanly every time, the other JPEG and
/// the first row read before and after.
#[test]
fn a_cut_jpeg_fails_its_rows_only() {
    let o = Opts {
        patch1: Some(|j: &mut Vec<u8>| {
            let n = j.len();
            j.truncate(n - 4);
        }),
        ..Default::default()
    };
    let (p, _d) = write("cut", &o);
    let s = Slide::open(&p).unwrap();
    for _ in 0..2 {
        check(
            &s.read_region(0, 0, 0, 16, H as u32).unwrap(),
            0,
            0,
            grid(1),
        );
        check(&s.read_region(0, 16, 0, 16, 256).unwrap(), 16, 0, grid(1));
        let e = s.read_region(0, 16, 256, 16, 16).unwrap_err().to_string();
        // the restart decoder's words for "VMS: block of 2 segments has 1
        // markers"
        assert!(
            e.contains("JPEG: block of 2 restart segments has 1 markers"),
            "{e}"
        );
    }
}

/// The macro image named by the key file is missing: the macro is an associated image, the
/// pyramid does not need it; the slide opens without it (the `.opt`, as optional, is skipped
/// when missing).
#[test]
fn a_missing_macro_does_not_take_the_slide_down() {
    let (p, _d) = write(
        "nomacro",
        &Opts {
            no_macro_file: true,
            ..Default::default()
        },
    );
    let s = Slide::open(&p).unwrap();
    assert!(s.associated_images().is_empty());
    check(
        &s.read_region(0, 0, 0, 32, H as u32).unwrap(),
        0,
        0,
        grid(1),
    );
}

/// Grids the reader cannot place, refused at open with what is wrong.
#[rstest]
#[case::no_restart_markers(Opts { replace1: Some(MACRO_JPEG.to_vec()), ..Default::default() }, "restart")]
#[case::other_row_count(Opts { replace1: Some(jpeg(2, 3, 1, |_, _| 9).0), ..Default::default() }, "line up")]
#[case::other_restart_interval(Opts { replace1: Some(jpeg(2, ROWS, 2, |_, _| 9).0), ..Default::default() }, "tile size")]
#[case::interval_not_dividing_rows(Opts { replace1: Some(jpeg(3, 2, 2, |_, _| 9).0), ..Default::default() }, "restart interval")]
#[case::not_a_jpeg(Opts { replace1: Some(b"not a jpeg at all".to_vec()), ..Default::default() }, "JPEG decode error: JPEG: no SOI")]
#[case::empty_jpeg(Opts { replace1: Some(Vec::new()), ..Default::default() }, "JPEG decode error: JPEG: no SOI")]
#[case::missing_jpeg(Opts { keys: vec![("ImageFile(1,0)", "gone.jpg")], ..Default::default() }, "not found: <dir>/gone.jpg")]
#[case::no_columns(Opts { keys: vec![("NoJpegColumns", "0")], ..Default::default() }, "JPEGs")]
#[case::huge_grid(Opts { keys: vec![("NoJpegColumns", "100000"), ("NoJpegRows", "100000")], ..Default::default() }, "JPEGs")]
#[case::cell_missing(Opts { keys: vec![("NoJpegColumns", "3")], ..Default::default() }, "no image 2")]
#[case::cell_twice(Opts { keys: vec![("ImageFile(0,0,0)", "s.jpg")], ..Default::default() }, "two images")]
#[case::cell_outside(Opts { keys: vec![("ImageFile(2,0)", "s.jpg")], ..Default::default() }, "outside")]
#[case::cell_negative(Opts { keys: vec![("ImageFile(-1,0)", "s.jpg")], ..Default::default() }, "outside")]
#[case::cell_garbage(Opts { keys: vec![("ImageFile(a,b)", "s.jpg")], ..Default::default() }, "coordinates")]
#[case::four_dimensions(Opts { keys: vec![("ImageFile(0,0,0,0)", "s.jpg")], ..Default::default() }, "dimensions")]
#[case::no_map(Opts { keys: vec![("MapFile", "")], ..Default::default() }, "map")]
#[case::traversal(Opts { keys: vec![("ImageFile(1,0)", "../s(1,0).jpg")], ..Default::default() }, "outside the slide")]
#[case::macro_traversal(Opts { keys: vec![("MacroImage", "../s_macro.jpg")], ..Default::default() }, "outside the slide")]
// a JPEG 20 pixels wide (3 MCUs, the last cut), a last column wider than
// the first
#[case::width_not_a_multiple_of_the_mcu(Opts { replace1: Some(narrow()), ..Default::default() }, "JPEG width 20 not a multiple of its MCU")]
#[case::wider_last_column(Opts { replace1: Some(jpeg(4, ROWS, 1, |_, _| 9).0), ..Default::default() }, "tiles across of JPEG 1 inconsistent")]
fn grids_refused(#[case] o: Opts, #[case] what: &str) {
    let (p, d) = write("refused", &o);
    let e = open_err(&p)
        .to_string()
        .replace(d.0.to_str().unwrap(), "<dir>");
    assert!(e.contains(what), "{e}");
}

/// A JPEG of 3 x ROWS MCUs, restart interval 1, its SOF saying 20 pixels wide.
fn narrow() -> Vec<u8> {
    let (mut j, _) = jpeg(3, ROWS, 1, |_, _| 9);
    // SOI, DQT (69 bytes), then the SOF: marker, length, precision, height, width
    assert_eq!(j[71..73], [0xff, 0xc0]);
    j[78..80].copy_from_slice(&20u16.to_be_bytes());
    j
}

/// A level holds one codec per
/// distinct JPEG header and `Loc::codec` is a `u16`: grids of 256 and of 257 distinct headers
/// (refused while it was a `u8`) open and read, each JPEG with its own header. The refusal past
/// 65,536 is `open::tests::a_level_holds_65536_jpeg_headers_and_no_more`.
#[rstest]
#[case::two_hundred_fifty_six(256, None)]
#[case::two_hundred_fifty_seven(257, None)]
fn jpeg_headers_of_a_level(#[case] n: u32, #[case] refused: Option<&str>) {
    let dir = TempDir::new(&format!("vms-headers-{n}"));
    let mut text = format!(
        "[Virtual Microscope Specimen]\r\nNoJpegColumns={n}\r\nNoJpegRows=1\r\nMapFile=m.jpg\r\n"
    );
    for c in 0..n {
        let (mut b, _) = jpeg(2, 1, 1, |x, y| grey(c % 2, x, y));
        // two AC quantization values of its own (unused by DC-only blocks): its own header
        b[8] = 1 + (c % 255) as u8;
        b[9] = 1 + (c / 255) as u8;
        std::fs::write(dir.0.join(format!("g{c}.jpg")), b).unwrap();
        text.push_str(&format!("ImageFile({c},0)=g{c}.jpg\r\n"));
    }
    std::fs::write(dir.0.join("m.jpg"), jpeg(1, 1, 1, |_, _| MAP_GREY).0).unwrap();
    let p = dir.0.join("g.vms");
    std::fs::write(&p, text).unwrap();
    match (Slide::open(&p), refused) {
        (Ok(s), None) => {
            let w = 16 * i64::from(n);
            check(
                &s.read_region(0, 0, 0, w as u32, 8).unwrap(),
                0,
                0,
                |x, _| {
                    let c = (x / 16) as u32;
                    [grey(c % 2, (x % 16 / 8) as u32, 0); 3]
                },
            );
        }
        (Err(e), Some(what)) => assert!(e.to_string().contains(what), "{e}"),
        (Ok(_), Some(what)) => panic!("opened, {what} expected"),
        (Err(e), None) => panic!("{e}"),
    }
}

/// A focal plane other than 0 naming a missing file is ignored; key values escaped as GLib
/// does are unescaped in the paths.
#[test]
fn other_planes_and_escapes() {
    let (p, d) = write(
        "planes",
        &Opts {
            keys: vec![("ImageFile(1,0,0)", "gone.jpg")],
            ..Default::default()
        },
    );
    let s = Slide::open(&p).unwrap();
    check(
        &s.read_region(0, 0, 0, 32, H as u32).unwrap(),
        0,
        0,
        grid(1),
    );
    // "s\s(1,0).jpg" is "s (1,0).jpg"
    std::fs::rename(d.0.join("s(1,0).jpg"), d.0.join("s (1,0).jpg")).unwrap();
    let text = std::fs::read_to_string(&p)
        .unwrap()
        .replace("ImageFile(1,0)=s(1,0).jpg", "ImageFile(1,0)=s\\s(1,0).jpg")
        .replace("ImageFile(1,0,0)=gone.jpg\r\n", "");
    std::fs::write(&p, text).unwrap();
    let s = Slide::open(&p).unwrap();
    check(
        &s.read_region(0, 0, 0, 32, H as u32).unwrap(),
        0,
        0,
        grid(1),
    );
}

// --- VMU ---

/// Writes a VMU slide: `files` (name, bytes) and the key file `slide.vmu`.
fn write_vmu(name: &str, key: &str, files: &[(&str, Vec<u8>)]) -> (PathBuf, TempDir) {
    let dir = TempDir::new(&format!("vmu-{name}"));
    for (n, b) in files {
        std::fs::write(dir.0.join(n), b).unwrap();
    }
    let p = dir.0.join("slide.vmu");
    std::fs::write(&p, key).unwrap();
    (p, dir)
}

/// Image 48 x 150 in three 16-wide columns (tile rows of 64, 64 and 22), map 12 x 38 in one,
/// a macro.
fn three_columns(extra: &[(&str, &str)]) -> (PathBuf, TempDir) {
    let mut keys = vec![("MacroImage", "macro.jpg")];
    keys.extend_from_slice(extra);
    write_vmu(
        "three",
        &vmu_key("img.ngr", "map.ngr", &keys),
        &[
            ("img.ngr", ngr_bytes(48, 150, 16, ngr_sample)),
            (
                "map.ngr",
                ngr_bytes(12, 38, 12, |x, y, c| ngr_sample(x + 1000, y, c)),
            ),
            ("macro.jpg", MACRO_JPEG.to_vec()),
        ],
    )
}

/// Every pixel of a window of level 0: [`ngr_sample`]s inside the level (`lw` x `lh`), white
/// outside.
fn check_vmu_window(s: &Slide, x: i64, y: i64, w: u32, h: u32, lw: i64, lh: i64) {
    let img = s.read_region(0, x, y, w, h).unwrap();
    for yy in 0..i64::from(h) {
        for xx in 0..i64::from(w) {
            let (lx, ly) = (x + xx, y + yy);
            let px = &img.data[((yy * i64::from(w) + xx) * 3) as usize..][..3];
            if lx < 0 || ly < 0 || lx >= lw || ly >= lh {
                assert_eq!(px, [255; 3], "pixel ({lx}, {ly})");
            } else {
                assert_eq!(px, ngr_pixel(lx as u32, ly as u32), "pixel ({lx}, {ly})");
            }
        }
    }
}

#[test]
fn columns_tile_rows_map_and_macro() {
    let (p, _d) = three_columns(&[
        ("SourceLens", "20,5"),
        ("PhysicalWidth", "24000"),
        ("PhysicalHeight", "75000"),
        ("Reference", "a\\sb"),
    ]);
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.flavor(), "hamamatsu");
    let l = s.levels();
    assert_eq!(l.len(), 2);
    assert_eq!((l[0].width, l[0].height, l[0].downsample), (48, 150, 1.0));
    assert_eq!((l[0].tile_width, l[0].tile_height), (16, 64));
    assert_eq!((l[1].width, l[1].height), (12, 38));
    assert_eq!((l[1].tile_width, l[1].tile_height), (12, 64));
    assert_eq!(l[1].downsample, (150.0 / 38.0 + 4.0) / 2.0);
    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "hamamatsu");
    assert_eq!(props["hamamatsu.BitsPerPixel"], "36");
    assert_eq!(props["hamamatsu.ImageFile"], "img.ngr");
    assert_eq!(props["hamamatsu.Reference"], "a\\sb", "raw values");
    assert_eq!(props["openslide.objective-power"], "20.5");
    assert_eq!(props["openslide.mpp-x"], "0.5");
    assert_eq!(props["openslide.mpp-y"], "0.5");
    assert!(!props.contains_key("openslide.comment"));

    check_vmu_window(&s, 0, 0, 48, 150, 48, 150);
    let map = s.read_region(1, 0, 0, 12, 38).unwrap();
    assert_eq!(&map.data[(37 * 12 + 11) * 3..][..3], ngr_pixel(1011, 37));

    assert_eq!(s.associated_images(), ["macro"]);
    let m = s.read_associated_image("macro").unwrap();
    assert_eq!((m.width, m.height), (24, 16));
    assert!(matches!(
        s.read_associated_image("label"),
        Err(Error::NoAssociatedImage(_))
    ));
}

/// Windows across column edges and tile rows, partly outside the level, at its last pixel and
/// one past it.
#[rstest]
#[case::column_and_row_edges(15, 63, 3, 3)]
#[case::partly_outside(-5, 120, 60, 40)]
#[case::two_columns_whole_height(31, 0, 2, 150)]
#[case::last_pixel(47, 149, 1, 1)]
#[case::one_past(48, 150, 2, 2)]
#[case::far_away(i64::MAX - 4, 0, 4, 4)]
fn windows_of_three_columns(#[case] x: i64, #[case] y: i64, #[case] w: u32, #[case] h: u32) {
    let (p, _d) = three_columns(&[]);
    let s = Slide::open(&p).unwrap();
    check_vmu_window(&s, x, y, w, h, 48, 150);
}

/// One column as wide as the image, a map as large as the image (downsample 1: allowed), no
/// macro, no pixel size.
#[test]
fn one_column_and_a_full_size_map() {
    let img = ngr_bytes(20, 65, 20, ngr_sample);
    let (p, _d) = write_vmu(
        "one",
        &vmu_key("i.ngr", "m.ngr", &[]),
        &[("i.ngr", img.clone()), ("m.ngr", img)],
    );
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.levels()[1].downsample, 1.0);
    assert!(s.associated_images().is_empty());
    assert!(!s.properties().contains_key("openslide.mpp-x"));
    let r = s.read_region(1, 0, 60, 20, 5).unwrap();
    assert_eq!(&r.data[(4 * 20 + 19) * 3..][..3], ngr_pixel(19, 64));
}

/// A file with both groups is VMS (OpenSlide checks it first): without JPEG columns it fails.
#[test]
fn both_groups_is_vms() {
    let key = format!(
        "{}[Virtual Microscope Specimen]\r\n",
        vmu_key("i.ngr", "m.ngr", &[])
    );
    let img = ngr_bytes(16, 16, 16, ngr_sample);
    let (p, _d) = write_vmu("both", &key, &[("i.ngr", img.clone()), ("m.ngr", img)]);
    let e = Slide::open(&p).err().unwrap().to_string();
    assert!(e.contains("VMS"), "{e}");
}

fn vmu_refused(name: &str, key: &str, image: Vec<u8>, map: Vec<u8>) -> String {
    let (p, _d) = write_vmu(name, key, &[("i.ngr", image), ("m.ngr", map)]);
    match Slide::open(&p) {
        Ok(_) => panic!("{name}: opened"),
        Err(e) => e.to_string(),
    }
}

fn vmu_key0() -> String {
    vmu_key("i.ngr", "m.ngr", &[])
}

/// A 32 x 70 image in two columns of 16.
fn ok() -> Vec<u8> {
    ngr_bytes(32, 70, 16, ngr_sample)
}

fn small() -> Vec<u8> {
    ngr_bytes(8, 10, 8, ngr_sample)
}

/// `ok()` with the i32 header field at `at` set to `v`.
fn ok_with(at: usize, v: i32) -> Vec<u8> {
    let mut b = ok();
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    b
}

#[rstest]
// OpenSlide refuses a partial last column too
#[case::partial_column(
    vmu_key0(),
    ngr_bytes(40, 70, 16, ngr_sample),
    small(),
    "not a multiple of column width"
)]
#[case::short(vmu_key0(), { let mut b = ok(); b.pop(); b }, small(), "samples end at")]
#[case::magic(vmu_key0(), { let mut b = ok(); b[0] = b'X'; b }, small(), "magic")]
#[case::column_width_0(vmu_key0(), ok_with(12, 0), small(), "column width 0")]
#[case::negative_height(vmu_key0(), ok_with(8, -70), small(), "height -70")]
#[case::data_offset_0(vmu_key0(), ok_with(24, 0), small(), "data at 0")]
#[case::data_past_the_end(vmu_key0(), ok_with(24, i32::MAX), small(), "samples end at")]
#[case::column_too_wide(vmu_key0(), { let mut b = ok_with(4, 1 << 30); b[12..16].copy_from_slice(&(1i32 << 30).to_le_bytes()); b }, small(), "too large")]
#[case::size_overflows(vmu_key0(), { let mut b = ok_with(4, i32::MAX); b[8..12].copy_from_slice(&i32::MAX.to_le_bytes()); b[12..16].copy_from_slice(&1i32.to_le_bytes()); b }, small(), "overflows")]
#[case::header_cut(vmu_key0(), ok()[..20].to_vec(), small(), "truncated")]
#[case::larger_map(vmu_key0(), small(), ok(), "map is larger")]
#[case::bits_per_pixel(vmu_key("i.ngr", "m.ngr", &[("BitsPerPixel", "24")]), ok(), small(), "BitsPerPixel")]
#[case::pixel_order(vmu_key("i.ngr", "m.ngr", &[("PixelOrder", "BGR")]), ok(), small(), "PixelOrder")]
#[case::cell_outside(vmu_key("i.ngr", "m.ngr", &[("ImageFile(1,0)", "i.ngr")]), ok(), small(), "outside")]
#[case::no_map(vmu_key("i.ngr", "", &[]), ok(), small(), "map")]
#[case::traversal(vmu_key("../i.ngr", "m.ngr", &[]), ok(), small(), "outside the slide")]
fn what_is_refused(
    #[case] key: String,
    #[case] image: Vec<u8>,
    #[case] map: Vec<u8>,
    #[case] what: &str,
) {
    let e = vmu_refused("refused", &key, image, map);
    assert!(e.contains(what), "{e}");
}

/// Focal planes other than 0 are ignored, even naming a missing file.
#[test]
fn vmu_other_focal_planes_are_ignored() {
    let layer = vmu_key("i.ngr", "m.ngr", &[("ImageFile(1)", "missing.ngr")]);
    let (p, _d) = write_vmu("layer", &layer, &[("i.ngr", ok()), ("m.ngr", small())]);
    let s = Slide::open(&p).unwrap();
    check_vmu_window(&s, 0, 0, 32, 70, 32, 70);
}

/// Samples starting past the 32-byte header (data offset 100): read from there.
#[test]
fn a_data_offset_past_the_header() {
    let mut img = ok();
    img[24..28].copy_from_slice(&100i32.to_le_bytes());
    img.splice(32..32, vec![0xee; 68]);
    let (p, _d) = write_vmu("offset", &vmu_key0(), &[("i.ngr", img), ("m.ngr", small())]);
    let s = Slide::open(&p).unwrap();
    check_vmu_window(&s, 0, 0, 32, 70, 32, 70);
}

/// The macro named by the key file is missing: an associated image, not needed by the levels;
/// the slide opens without it.
#[test]
fn vmu_missing_macro_does_not_take_the_slide_down() {
    let key = vmu_key("i.ngr", "m.ngr", &[("MacroImage", "gone.jpg")]);
    let (p, _d) = write_vmu("nomacro", &key, &[("i.ngr", ok()), ("m.ngr", small())]);
    let s = Slide::open(&p).unwrap();
    assert!(s.associated_images().is_empty());
    check_vmu_window(&s, 0, 0, 32, 70, 32, 70);
}

/// Tiles are kept across opens by the versions of the slide's files: an image file written in
/// place (same size, same inode, the key file untouched) is read anew, not served from the tiles
/// of the previous version.
#[test]
fn a_companion_written_in_place_is_read_anew() {
    let (p, d) = three_columns(&[]);
    let read = || {
        Slide::open(&p)
            .unwrap()
            .read_region(0, 0, 0, 48, 150)
            .unwrap()
            .data
    };
    let first = read();
    assert_eq!(read(), first, "reopened: the same tiles");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let other = ngr_bytes(48, 150, 16, |x, y, c| ngr_sample(x + 7, y, c));
    std::fs::write(d.0.join("img.ngr"), &other).unwrap();
    let s = Slide::open(&p).unwrap();
    let img = s.read_region(0, 0, 0, 48, 150).unwrap();
    assert_ne!(img.data, first, "not the previous version's tiles");
    assert_eq!(&img.data[..3], ngr_pixel(7, 0));
}

// --- against the golden tables ---

/// Every level, its geometry, the properties, the macro and windows of every level, cold and
/// warm, equal to the recorded answers; from files and, with the feature, from a store.
#[rstest]
#[case::opt(Opts { opt: Some(None), ..Default::default() })]
#[case::no_opt(Opts::default())]
#[case::short_opt(Opts { opt: Some(Some(vec![0, 0, 0])), ..Default::default() })]
#[case::no_macro(Opts { no_macro_file: true, ..Default::default() })]
#[case::macro_header_of_17_mib(Opts { macro_jpeg: Some(macro_after_app(17 << 20)), ..Default::default() })]
fn vms_reads_as_recorded(#[case] o: Opts) {
    let (p, d) = write("golden", &o);
    same_as_recorded(&p, &d, "s.vms");
}

#[test]
fn vmu_reads_as_recorded() {
    let (p, d) = three_columns(&[("PhysicalWidth", "24000")]);
    same_as_recorded(&p, &d, "slide.vmu");
}

fn same_as_recorded(p: &std::path::Path, d: &TempDir, key: &str) {
    golden_summary!("vms", p);
    let gold = golden!("vms", p).unwrap();
    let opened = vec![("file", engine().open(p).unwrap())];
    #[cfg(feature = "object-store")]
    let opened = {
        let mut opened = opened;
        let e = engine();
        let loc = in_store(&e, d, key);
        opened.push(("store", e.open(loc).unwrap()));
        opened
    };
    #[cfg(not(feature = "object-store"))]
    let _ = (d, key);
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
        assert_eq!(geo(s.levels()), want, "{how}");
        assert_eq!(s.properties(), gold.properties(), "{how}");
        let names: Vec<String> = s.associated().iter().map(|a| a.name.clone()).collect();
        assert_eq!(names, gold.associated_images(), "{how}");
        for n in &names {
            let (a, b) = (
                s.read_associated(n).unwrap(),
                gold.read_associated_image(n).unwrap(),
            );
            assert_eq!((a.width(), a.height()), (b.width, b.height), "{how} {n}");
            assert_eq!(a.as_bytes(), b.data, "{how} {n}");
        }
        for pass in ["cold", "warm"] {
            for (l, &(w, h, ..)) in want.iter().enumerate() {
                let (w, h) = (w as i64, h as i64);
                for (x, y, rw, rh) in [
                    (0, 0, w as u32, h as u32),
                    (-3, -5, 20, 30),
                    (w / 2 - 3, h / 2 - 7, 9, 17),
                    (w - 2, h - 2, 5, 5),
                ] {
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
}

/// The files of `d` in a new store in memory on `engine`; the location of `key`.
#[cfg(feature = "object-store")]
fn in_store(engine: &Engine, d: &TempDir, key: &str) -> crate::Location {
    use std::sync::Arc;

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
    let host = format!("mem://vms-{}", d.0.file_name().unwrap().to_str().unwrap());
    let host = host.replace(['_', '.'], "-").to_lowercase();
    engine.remotes().with_client(&host, store).unwrap();
    crate::Location::Url(format!("{host}/{key}"))
}

/// A VMS of `cols` x `rows` JPEGs of 2 x `mcu_rows` MCUs (one-MCU segments), with an `.opt`
/// when `opt`, a 1 x 1 map and the macro.
fn write_grid(name: &str, cols: u32, rows: u32, mcu_rows: u32, opt: bool) -> (PathBuf, TempDir) {
    let dir = TempDir::new(&format!("vms-grid-{name}"));
    let mut text = format!(
        "[Virtual Microscope Specimen]\r\nNoJpegColumns={cols}\r\nNoJpegRows={rows}\r\nMapFile=m.jpg\r\nMacroImage=macro.jpg\r\n"
    );
    let mut recs = Vec::new();
    for r in 0..rows {
        for c in 0..cols {
            let j = r * cols + c;
            let (b, starts) = jpeg(2, mcu_rows, 1, |x, y| grey(j, x, y));
            let f = format!("g{c}_{r}.jpg");
            std::fs::write(dir.0.join(&f), b).unwrap();
            text.push_str(&format!("ImageFile({c},{r})={f}\r\n"));
            recs.extend(starts);
        }
    }
    if opt {
        let o: Vec<u8> = recs
            .iter()
            .flat_map(|&v| {
                let mut r = vec![0u8; 40];
                r[..8].copy_from_slice(&v.to_le_bytes());
                r
            })
            .collect();
        std::fs::write(dir.0.join("g.opt"), o).unwrap();
        text.push_str("OptimisationFile=g.opt\r\n");
    }
    std::fs::write(dir.0.join("m.jpg"), jpeg(1, 1, 1, |_, _| MAP_GREY).0).unwrap();
    std::fs::write(dir.0.join("macro.jpg"), MACRO_JPEG).unwrap();
    let p = dir.0.join("g.vms");
    std::fs::write(&p, text).unwrap();
    (p, dir)
}

/// Grids of several JPEG rows: rows of 34 MCU rows do not hold whole blocks of 32 (the blocks
/// are placed one by one), rows of 64 do (a grid of blocks); with and without `.opt`.
#[rstest]
#[case::placed(34, false)]
#[case::placed_opt(34, true)]
#[case::grid(64, false)]
#[case::grid_opt(64, true)]
fn grids_of_several_rows_read_as_recorded(#[case] mcu_rows: u32, #[case] opt: bool) {
    let (p, d) = write_grid(&format!("{mcu_rows}-{opt}"), 2, 3, mcu_rows, opt);
    same_as_recorded(&p, &d, "g.vms");
}

/// The items of each placed level and their spatial index are charged against `tile_table_bytes`
/// before they are built: the least budget that opens is what they are charged, one byte less is
/// refused. Grid levels have neither.
#[rstest]
#[case::two_jpegs(write("charged", &Opts::default()), 0)]
#[case::placed(write_grid("charged", 2, 3, 34, false), 2)]
#[case::placed_opt(write_grid("charged-opt", 2, 3, 34, true), 2)]
#[case::grid(write_grid("charged-grid", 2, 3, 64, false), 0)]
fn the_spatial_indices_are_charged(#[case] slide: (PathBuf, TempDir), #[case] placed: usize) {
    use crate::{
        OpenOptions,
        core::limits::Limits,
        formats::placed::{least_table_budget, placed_charge},
    };
    let (p, _dir) = slide;
    let e = engine();
    let (least, s) = least_table_budget(|b| {
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(b),
            ..Limits::DEFAULT
        };
        e.open_with(&p, OpenOptions::default().with_limits(limits))
    });
    let (charge, levels) = placed_charge(&s);
    assert_eq!(levels, placed);
    // nothing else of a VMS open is charged to `tile_table_bytes`; a budget is 1 at least
    assert_eq!(least, charge.max(1));
}

/// A VMS JPEG without `.opt` larger than the scan's first piece used to
/// reach in the rounds allowed (1 MiB under `plan_rounds` 1; the real CMU slide fails past
/// 191 MiB under 8), read cold at its bottom with pread and from a store: the scan's pieces
/// reach the end of the JPEG within the rounds left, are held one round and not kept; the read
/// is as recorded, and the metadata cache holds the rows' offsets, not the JPEG.
#[test]
#[cfg_attr(
    lamelle_asan,
    ignore = "an 8192-pixel JPEG decoded cold: minutes under AddressSanitizer"
)]
fn a_large_jpeg_without_opt_reads_cold_anywhere() {
    let dir = TempDir::new("vms-large");
    // 1024 x 1024 MCUs, a segment a row
    let (j, _) = jpeg(1024, 1024, 1024, |x, y| grey(0, x, y));
    assert!(j.len() > 2 << 20, "{} bytes", j.len());
    std::fs::write(dir.0.join("l.jpg"), &j).unwrap();
    std::fs::write(dir.0.join("m.jpg"), jpeg(1, 1, 1, |_, _| MAP_GREY).0).unwrap();
    let text = "[Virtual Microscope Specimen]\r\nNoJpegColumns=1\r\nNoJpegRows=1\r\nImageFile=l.jpg\r\nMapFile=m.jpg\r\n";
    let p = dir.0.join("l.vms");
    std::fs::write(&p, text).unwrap();
    golden_summary!("vms", &p);
    let gold = golden!("vms", &p).unwrap();
    let limits = crate::core::limits::Limits {
        plan_rounds: 1,
        ..Default::default()
    };
    let opts = crate::OpenOptions::default().with_limits(limits);
    let pread = engine();
    let s = pread.open_with(&p, opts.clone().with_mmap(false)).unwrap();
    let opened = vec![("pread", pread, s)];
    #[cfg(feature = "object-store")]
    let opened = {
        let mut opened = opened;
        let e = engine();
        let loc = in_store(&e, &dir, "l.vms");
        let s = e.open_with(loc, opts).unwrap();
        opened.push(("store", e, s));
        opened
    };
    for (how, e, s) in opened {
        assert_eq!((s.levels()[0].width, s.levels()[0].height), (8192, 8192));
        for (x, y) in [(8192 - 40, 8192 - 40), (0, 0), (4000, 4100)] {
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

/// A VMS of `cols` JPEGs side by side of 1024 x 1024 MCUs (a segment a row, about 3.4 MB
/// each), without `.opt`; the slide and its recorded answers.
fn large_jpegs(name: &str, cols: u32) -> (PathBuf, TempDir, Stored) {
    let dir = TempDir::new(name);
    let (j, _) = jpeg(1024, 1024, 1024, |x, y| grey(0, x, y));
    let mut text = format!(
        "[Virtual Microscope Specimen]\r\nNoJpegColumns={cols}\r\nNoJpegRows=1\r\nMapFile=m.jpg\r\n"
    );
    for c in 0..cols {
        std::fs::write(dir.0.join(format!("l{c}.jpg")), &j).unwrap();
        text.push_str(&format!("ImageFile({c},0)=l{c}.jpg\r\n"));
    }
    std::fs::write(dir.0.join("m.jpg"), jpeg(1, 1, 1, |_, _| MAP_GREY).0).unwrap();
    let p = dir.0.join("l.vms");
    std::fs::write(&p, text).unwrap();
    golden_summary!("vms", &p);
    let gold = golden!("vms", &p).unwrap();
    (p, dir, gold)
}

/// The slide at `p` opened under `limits` with pread and, with the feature, from a store.
fn cold_sources(
    p: &std::path::Path,
    dir: &TempDir,
    limits: crate::core::limits::Limits,
) -> Vec<(&'static str, Engine, crate::api::Slide)> {
    let opts = crate::OpenOptions::default().with_limits(limits);
    let pread = engine();
    let s = pread.open_with(p, opts.clone().with_mmap(false)).unwrap();
    let opened = vec![("pread", pread, s)];
    #[cfg(feature = "object-store")]
    let opened = {
        let mut opened = opened;
        let e = engine();
        let loc = in_store(&e, dir, "l.vms");
        let s = e.open_with(loc, opts).unwrap();
        opened.push(("store", e, s));
        opened
    };
    #[cfg(not(feature = "object-store"))]
    let _ = (dir, opts);
    opened
}

/// Five JPEGs without `.opt` read cold across their bottom rows in one read, under a
/// `tile_table_bytes` of 8 MiB: each scan asks for a piece of a quarter of it, five do not fit
/// together. The executor shortens them to fit, so the first read is as recorded (without
/// shortening it failed every attempt with "tile_table_bytes of 10485760 is over its limit"), with
/// pread and from a store.
#[test]
#[cfg_attr(
    lamelle_asan,
    ignore = "five 8192-pixel JPEGs decoded cold: minutes under AddressSanitizer"
)]
fn several_jpegs_without_opt_scan_in_one_read() {
    let (p, dir, gold) = large_jpegs("vms-many", 5);
    let limits = crate::core::limits::Limits {
        tile_table_bytes: ByteSize::mib(8),
        ..Default::default()
    };
    let want = gold
        .read_region(0, 0, 8192 - 40, 5 * 8192, 32)
        .unwrap()
        .data;
    for (how, e, s) in cold_sources(&p, &dir, limits) {
        let got = s
            .read(crate::ReadRequest::at_level(0, 0, 8192 - 40, 5 * 8192, 32))
            .unwrap();
        assert!(got.as_bytes() == want, "{how}");
        let (held, _) = e.core().meta().usage();
        assert!(held < 1 << 20, "{how}: {held} bytes in the metadata cache");
    }
}

/// Five JPEGs without `.opt` read cold across their bottom rows in one
/// read, under a `tile_table_bytes` of 4 MiB: each scan misses 1 MiB a round, so the five misses
/// do not fit together (at `c0550c1a` every attempt failed with `LimitExceeded`). The executor
/// serves the pieces that fit in seven eighths of the room and the others ask again in a later
/// round, so the first read is as recorded, with pread and from a store.
#[test]
#[cfg_attr(
    lamelle_asan,
    ignore = "five 8192-pixel JPEGs decoded cold: minutes under AddressSanitizer"
)]
fn misses_that_do_not_fit_together_are_served_in_turn() {
    let (p, dir, gold) = large_jpegs("vms-turns", 5);
    let limits = crate::core::limits::Limits {
        tile_table_bytes: ByteSize::mib(4),
        ..Default::default()
    };
    let want = gold
        .read_region(0, 0, 8192 - 40, 5 * 8192, 32)
        .unwrap()
        .data;
    for (how, _e, s) in cold_sources(&p, &dir, limits) {
        let got = s
            .read(crate::ReadRequest::at_level(0, 0, 8192 - 40, 5 * 8192, 32))
            .unwrap_or_else(|e| panic!("{how}: {e}"));
        assert!(got.as_bytes() == want, "{how}");
    }
}

/// A scan that takes several rounds resumes from the last row it kept,
/// in pieces of a quarter of `tile_table_bytes` (1 MiB here). Each piece starts at the last row
/// kept, a little before the end of the piece before, and ends past it: it moves the scan
/// forward, so no round is charged (were the second piece charged, a cold read under
/// `plan_rounds` 1 would fail short of the bottom of the 3.4 MB JPEG). The cold read reaches
/// the bottom in one read, as recorded, and the
/// next read too, from the rows kept.
#[test]
#[cfg_attr(
    lamelle_asan,
    ignore = "an 8192-pixel JPEG decoded cold: minutes under AddressSanitizer"
)]
fn a_scan_resumes_across_rounds_and_reads() {
    let (p, dir, gold) = large_jpegs("vms-resume", 1);
    let limits = crate::core::limits::Limits {
        tile_table_bytes: ByteSize::mib(4),
        plan_rounds: 1,
        ..Default::default()
    };
    let want = gold
        .read_region(0, 8192 - 40, 8192 - 40, 32, 32)
        .unwrap()
        .data;
    for (how, _e, s) in cold_sources(&p, &dir, limits) {
        let region = || crate::ReadRequest::at_level(0, 8192 - 40, 8192 - 40, 32, 32);
        for read in ["cold", "again"] {
            let got = s
                .read(region())
                .unwrap_or_else(|e| panic!("{how}, {read}: {e}"));
            assert!(got.as_bytes() == want, "{how}, {read}");
        }
    }
}

/// On the real slide: the CMU VMS of `fmt/vms0` (under `LAMELLE_TEST_DATA` or `tests/data`)
/// without its `.opt` (the key file's `OptimisationFile` line removed, the JPEGs hard-linked: run
/// with `TMPDIR` on the data's file system), read cold down level 0 at the rows y = 38144, 41958
/// and 53401 with pread and mapped, as recorded. `cargo nextest run -p lamelle --cargo-profile ci
/// --run-ignored only -E 'test(real_cmu_without_opt)'`.
#[test]
#[ignore = "a real slide; run in an optimised build"]
fn real_cmu_without_opt_reads_cold_anywhere() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let src = std::env::var_os("LAMELLE_TEST_DATA")
        .map(PathBuf::from)
        .into_iter()
        .chain([root.join("tests/data")])
        .map(|d| d.join("fmt/vms0"))
        .find(|d| d.join("CMU.vms").is_file())
        .expect("no fmt/vms0/CMU.vms under LAMELLE_TEST_DATA or tests/data");
    let dir = TempDir::new("cmu-noopt");
    for f in std::fs::read_dir(&src).unwrap() {
        let f = f.unwrap();
        let name = f.file_name();
        if name == "CMU.vms" || name == "CMU.opt" {
            continue;
        }
        std::fs::hard_link(f.path(), dir.0.join(&name))
            .unwrap_or_else(|e| panic!("{name:?}: {e} (TMPDIR on the data's file system?)"));
    }
    let key = std::fs::read_to_string(src.join("CMU.vms")).unwrap();
    let key: String = key
        .split_inclusive('\n')
        .filter(|l| !l.starts_with("OptimisationFile"))
        .collect();
    let p = dir.0.join("CMU.vms");
    std::fs::write(&p, key).unwrap();
    let gold = golden!("vms", &p).unwrap();
    let height = gold.levels()[0].height as i64;
    let mut ys = vec![38144, 41958, 53401];
    ys.extend([0.1, 0.3, 0.5, 0.7, 0.9, 0.999].map(|f| (height as f64 * f) as i64));
    for (how, mmap) in [("pread", false), ("mapped", true)] {
        for &y in &ys {
            // a new engine each time: a cold read, nothing found before
            let s = engine()
                .open_with(&p, crate::OpenOptions::default().with_mmap(mmap))
                .unwrap();
            let got = s
                .read(crate::ReadRequest::at_level(0, 0, y, 256, 256))
                .unwrap_or_else(|e| panic!("{how} y={y}: {e}"));
            let want = gold.read_region(0, 0, y, 256, 256).unwrap().data;
            assert!(got.as_bytes() == want, "{how} y={y}");
            eprintln!("{how} y={y} of {height}: identical");
        }
    }
}

// --- damaged slides ---

/// A VMU slide (key file, image and map NGRs, macro): each case damages one of its files, the
/// headers of the NGRs (sizes, column width, data offset) or the key file (names, groups,
/// `BitsPerPixel`), or cuts it.
#[test]
fn damaged_vmu_fails_cleanly() {
    let key = vmu_key(
        "i.ngr",
        "m.ngr",
        &[("MacroImage", "macro.jpg"), ("PhysicalWidth", "48000")],
    );
    let files = [
        ("slide.vmu", key.into_bytes()),
        ("i.ngr", ngr_bytes(48, 150, 16, ngr_sample)),
        ("m.ngr", ngr_bytes(12, 38, 12, ngr_sample)),
        ("macro.jpg", MACRO_JPEG.to_vec()),
    ];
    crate::formats::restart_damage::run(&files, "slide.vmu", 64, 1200, 0x5851_f42d);
}

/// A VMS slide of two JPEG rows (placed blocks), an `.opt`, a map and a macro: each case
/// damages one of its files (headers, entropy data, records) or cuts it.
#[test]
fn damaged_vms_fails_cleanly() {
    let (_, d) = write_grid("damaged", 2, 2, 34, true);
    let mut files = Vec::new();
    for f in std::fs::read_dir(&d.0).unwrap() {
        let f = f.unwrap();
        let name = f.file_name().into_string().unwrap();
        files.push((name, std::fs::read(f.path()).unwrap()));
    }
    files.sort();
    let files: Vec<(&str, Vec<u8>)> = files.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    crate::formats::restart_damage::run(
        &files,
        "g.vms",
        1 << 12,
        if cfg!(lamelle_asan) { 240 } else { 1200 },
        0x0bad_5eed,
    );
}

/// Each JPEG decodes with its own header. The 257th distinct header
/// (codec index 256) has a DC quantization of 2 and the others 1, so a wrong or truncated codec
/// index changes JPEG 256's pixels; read as recorded.
#[test]
fn each_jpeg_decodes_with_its_own_header() {
    let n = 257u32;
    let dir = TempDir::new("vms-own-header");
    let mut text = format!(
        "[Virtual Microscope Specimen]\r\nNoJpegColumns={n}\r\nNoJpegRows=1\r\nMapFile=m.jpg\r\n"
    );
    for c in 0..n {
        let (mut b, _) = jpeg(2, 1, 1, |_, _| 100);
        b[7] = if c == 256 { 2 } else { 1 };
        b[8] = 1 + (c % 255) as u8;
        b[9] = 1 + (c / 255) as u8;
        std::fs::write(dir.0.join(format!("g{c}.jpg")), b).unwrap();
        text.push_str(&format!("ImageFile({c},0)=g{c}.jpg\r\n"));
    }
    std::fs::write(dir.0.join("m.jpg"), jpeg(1, 1, 1, |_, _| MAP_GREY).0).unwrap();
    let p = dir.0.join("g.vms");
    std::fs::write(&p, text).unwrap();
    let w = 16 * n;
    golden_summary!("vms", &p);
    let want = golden!("vms", &p)
        .unwrap()
        .read_region(0, 0, 0, w, 8)
        .unwrap()
        .data;
    let e = engine();
    let s = e.open(&p).unwrap();
    let got = s.read(crate::ReadRequest::at_level(0, 0, 0, w, 8)).unwrap();
    let got = got.as_bytes();
    assert_eq!(got.len(), want.len());
    let bad: Vec<usize> = (0..want.len())
        .filter(|&i| got[i] != want[i])
        .take(4)
        .collect();
    assert!(bad.is_empty(), "first differing bytes {bad:?}");
    // the probe itself: JPEG 256 differs from JPEG 255
    let px = |x: usize| want[x * want.len() / (w as usize * 8)];
    assert_ne!(px(16 * 256), px(16 * 255), "probe: headers decode the same");
}

/// A scan under a `tile_table_bytes` small enough that the executor shortens its pieces, and
/// one to eight rounds: the shortened pieces charge no round the read cannot pay, and the
/// pixels are as recorded.
#[test]
#[cfg_attr(
    lamelle_asan,
    ignore = "an 8192-pixel JPEG decoded cold, 18 times: minutes under AddressSanitizer"
)]
fn a_scan_under_tight_tables_reads_as_recorded() {
    let (p, dir, gold) = large_jpegs("vms-rv-tight", 1);
    let want = gold
        .read_region(0, 8192 - 40, 8192 - 40, 32, 32)
        .unwrap()
        .data;
    for ttb in [5u64 << 19, 3 << 20, 4 << 20] {
        for rounds in [1u64, 2, 8] {
            let limits = crate::core::limits::Limits {
                tile_table_bytes: ByteSize::bytes(ttb),
                plan_rounds: rounds,
                ..Default::default()
            };
            for (how, _e, s) in cold_sources(&p, &dir, limits) {
                let got = s.read(crate::ReadRequest::at_level(
                    0,
                    8192 - 40,
                    8192 - 40,
                    32,
                    32,
                ));
                let got = got.unwrap_or_else(|e| panic!("ttb={ttb} rounds={rounds} {how}: {e}"));
                assert!(
                    got.as_bytes() == want,
                    "ttb={ttb} rounds={rounds} {how}: pixels differ"
                );
            }
        }
    }
}

// --- the macro's header ---

/// The macro JPEG after APP5 segments of `total` bytes or more (a header that long).
fn macro_after_app(total: usize) -> Vec<u8> {
    let mut j = vec![0xff, 0xd8];
    let mut put = 0;
    while put < total {
        let seg = (total - put).clamp(4, 0xffff + 2);
        let len = u16::try_from(seg - 2).unwrap();
        j.extend_from_slice(&[0xff, 0xe5]);
        j.extend_from_slice(&len.to_be_bytes());
        j.extend(std::iter::repeat_n(0x11u8, seg - 4));
        put += seg;
    }
    j.extend_from_slice(&MACRO_JPEG[2..]);
    j
}

/// A macro whose header is longer than `tile_bytes` (200 KiB against 100 KiB): the open reads
/// no further than `tile_bytes` for its size, so the header never ends there, and the macro is
/// listed empty; reading it gives that error. Without the bound the open would read the whole
/// header and list it as 24 x 16.
#[test]
fn a_macro_header_past_tile_bytes_is_listed_empty() {
    let (p, _d) = write(
        "macro-header-past-tile-bytes",
        &Opts {
            macro_jpeg: Some(macro_after_app(200 << 10)),
            ..Default::default()
        },
    );
    let limits = crate::Limits {
        tile_bytes: ByteSize::kib(100),
        ..crate::Limits::DEFAULT
    };
    let s = engine()
        .open_with(&p, crate::OpenOptions::default().with_limits(limits))
        .unwrap();
    let listed: Vec<_> = s.associated().iter().map(|a| (a.width, a.height)).collect();
    assert_eq!(listed, [(0, 0)]);
    let e = s.read_associated("macro").unwrap_err();
    assert_eq!(e.kind(), crate::ErrorKind::BadInput, "{e}");
    assert!(e.to_string().contains("no scan"), "{e}");
}

/// A macro of a 200 KiB header against `tile_bytes` one under its length and at it: the open reads
/// its header and lists it with its size either way; under, each read fails on the limit; at, it
/// reads.
#[rstest]
#[case::under(-1, false)]
#[case::at(0, true)]
fn a_macro_against_tile_bytes(#[case] off: i64, #[case] reads: bool) {
    let jpeg = macro_after_app(200 << 10);
    let tile_bytes = (jpeg.len() as u64).checked_add_signed(off).unwrap();
    let (p, _d) = write(
        "macro-tile-bytes",
        &Opts {
            macro_jpeg: Some(jpeg),
            ..Default::default()
        },
    );
    let limits = crate::Limits {
        tile_bytes: ByteSize::bytes(tile_bytes),
        ..crate::Limits::DEFAULT
    };
    let s = engine()
        .open_with(&p, crate::OpenOptions::default().with_limits(limits))
        .unwrap();
    let listed: Vec<_> = s.associated().iter().map(|a| (a.width, a.height)).collect();
    assert_eq!(listed, [(24, 16)]);
    for _ in 0..2 {
        match s.read_associated("macro") {
            Ok(m) => {
                assert!(reads, "read under {tile_bytes}");
                assert_eq!((m.width(), m.height()), (24, 16));
            }
            Err(e) => {
                assert!(!reads, "{e}");
                let mut e = &e;
                while let Error::Shared(inner) = e {
                    e = &**inner;
                }
                assert!(
                    matches!(
                        e,
                        Error::LimitExceeded {
                            limit: crate::core::error::Limit::TileBytes,
                            ..
                        }
                    ),
                    "{e:?}"
                );
            }
        }
    }
}

/// A macro whose JPEG frame declares a side of 0 (a DNL height, or damaged) has no size before
/// its scan: listed with size 0, a JPEG decode error on each read, as recorded (the
/// shared associated-JPEG sizing).
#[test]
fn a_macro_frame_of_size_0_is_damaged() {
    use crate::formats::associated::frame_0::{SIDES, check, with_frame};
    for (w, h) in SIDES {
        let (p, _d) = write(
            "macro-size-0",
            &Opts {
                macro_jpeg: Some(with_frame(MACRO_JPEG, w, h)),
                ..Default::default()
            },
        );
        let s = engine().open(&p).unwrap();
        golden_summary!("vms", &p);
        let gold = golden!("vms", &p).unwrap();
        check(&s, &gold, "macro", &format!("{w}x{h}"));
    }
}

/// The VMS fuzz seed: the slide of [`write`] with its `.opt`, in the fuzz target's layout.
#[cfg(feature = "fuzzing")]
#[test]
#[ignore = "writes the fuzz seeds: LAMELLE_FUZZ_SEEDS=<dir>"]
fn write_fuzz_seed() {
    let (_, d) = write(
        "fuzz-seed",
        &Opts {
            opt: Some(None),
            ..Default::default()
        },
    );
    let files: Vec<(String, Vec<u8>)> = std::fs::read_dir(&d.0)
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(&p).unwrap())
        })
        .collect();
    let input = crate::fuzzing::bundle_input("vms", &files);
    crate::fuzzing::write_fuzz_seed("vms", "two-columns", &input);
}
