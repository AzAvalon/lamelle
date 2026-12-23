//! The MIRAX driver: edge cases of the layout and of the open (through [`Slide`], a thin
//! adapter with per-call methods), hostile `Slidedat.ini` and `Index.dat` files, faults at the
//! reads of an open, and slides read against the golden tables, from files, a directory in
//! memory and a store.
//!
//! The slides are written here: `Slidedat.ini`, `Index.dat` and data files of BMP24 camera
//! images (every pixel known).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use lamelle_testkit::slides::{MACRO_JPEG, TempDir, symlink_file};
use rstest::rstest;

use super::open::{i32_at, set_bounds};
use crate::{
    Access, Blob, BoxFut, ByteSize, Container, Error, ErrorKind, Level, Location, StorageClass,
    StorageError, Version,
    api::Engine,
    core::io::{MemBlob, MemDir},
    formats::properties::Properties,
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

    fn levels(&self) -> &[Level] {
        self.0.levels()
    }

    fn properties(&self) -> &BTreeMap<String, String> {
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

    fn container(&self) -> Container {
        self.0.info().container
    }
}

/// An engine of two decode threads.
fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

// --- edge cases of the layout ---

/// Background: IMAGE_FILL_COLOR_BGR 0x102030.
const BG: [u8; 3] = [0x30, 0x20, 0x10];

/// Pixel (x, y) of camera image `img` of level `level`.
fn mpx(level: usize, img: usize, x: u32, y: u32) -> [u8; 3] {
    [
        (level * 100 + img * 20 + 1) as u8,
        (x * 30 + 2) as u8,
        (y * 30 + 4) as u8,
    ]
}

/// A `w` x `h` bottom-up BMP24 of [`mpx`].
fn bmp(level: usize, img: usize, w: u32, h: u32) -> Vec<u8> {
    let row = (w * 3).div_ceil(4) * 4;
    let mut b = b"BM".to_vec();
    b.extend_from_slice(&(54 + row * h).to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&54u32.to_le_bytes());
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&(w as i32).to_le_bytes());
    b.extend_from_slice(&(h as i32).to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&24u16.to_le_bytes());
    b.extend_from_slice(&[0; 24]);
    for y in (0..h).rev() {
        let mut r = Vec::new();
        for x in 0..w {
            let [cr, cg, cb] = mpx(level, img, x, y);
            r.extend_from_slice(&[cb, cg, cr]);
        }
        r.resize(row as usize, 0);
        b.extend_from_slice(&r);
    }
    b
}

/// A record of `Index.dat`: image index, data file, offset, length.
#[derive(Clone, Copy)]
struct Rec {
    idx: i32,
    file: i32,
    offset: i32,
    len: i32,
}

/// What a test changes in the slide.
#[derive(Clone, Default)]
struct Opts {
    /// VIMSLIDE_POSITION_BUFFER: level-0 camera positions (flag, x, y).
    positions: Option<Vec<(u8, i32, i32)>>,
    /// A macro (Scan data layer) record, its JPEG in Data0000.
    with_macro: bool,
    /// Level-0 records in two linked pages.
    two_pages: bool,
    /// A second record for image 3 of level 0, showing image 1's pixels (later replaces).
    duplicate: bool,
    /// SLIDE_ID, in `Slidedat.ini` and in the header of `Index.dat`.
    id: Option<&'static str>,
}

/// Where the pointers of `Index.dat` are, for patching.
struct Fields {
    hier_ptr: usize,
    nonhier_ptr: usize,
    slots: Vec<usize>,
    pages: Vec<usize>,
    /// The page of each non-hierarchical item: its offset, size and file at +16, +20, +24.
    items: Vec<usize>,
}

struct Built {
    ini: Vec<(String, Vec<(String, String)>)>,
    index: Vec<u8>,
    data: Vec<Vec<u8>>,
    at: Fields,
}

impl Built {
    fn ini_text(&self) -> String {
        let mut s = String::new();
        for (g, kv) in &self.ini {
            s.push_str(&format!("[{g}]\r\n"));
            for (k, v) in kv {
                s.push_str(&format!("{k}={v}\r\n"));
            }
        }
        s
    }

    /// Sets (or adds) `key` of `group`; `None` removes it.
    fn set(&mut self, group: &str, key: &str, v: Option<&str>) {
        let g = match self.ini.iter().position(|(n, _)| n == group) {
            Some(i) => &mut self.ini[i].1,
            None => {
                self.ini.push((group.into(), Vec::new()));
                &mut self.ini.last_mut().unwrap().1
            }
        };
        g.retain(|(k, _)| k != key);
        if let Some(v) = v {
            g.push((key.into(), v.into()));
        }
    }

    fn patch(&mut self, at: usize, v: i32) {
        self.index[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// The files of the slide by path: `s.mrxs`, `s/...`.
    fn files(&self) -> Vec<(String, Vec<u8>)> {
        let mut f = vec![
            ("s.mrxs".to_string(), Vec::new()),
            ("s/Slidedat.ini".to_string(), self.ini_text().into_bytes()),
            ("s/Index.dat".to_string(), self.index.clone()),
        ];
        for (i, b) in self.data.iter().enumerate() {
            f.push((format!("s/Data{i:04}.dat"), b.clone()));
        }
        f
    }

    /// Writes `dir/s.mrxs`, `dir/s/...`; returns the path of the `.mrxs`.
    fn write(&self, dir: &TempDir) -> PathBuf {
        std::fs::create_dir_all(dir.0.join("s")).unwrap();
        for (name, b) in self.files() {
            std::fs::write(dir.0.join(name), b).unwrap();
        }
        dir.0.join("s.mrxs")
    }

    /// The slide in a directory in memory.
    fn in_memory(&self) -> Location {
        mem_dir(self.files())
    }
}

/// A directory in memory of `files`; the location of `s.mrxs` in it.
fn mem_dir(files: Vec<(String, Vec<u8>)>) -> Location {
    let mut dir = MemDir::new();
    for (n, b) in files {
        dir = dir.with(&n, b).unwrap();
    }
    Location::Dir(Arc::new(dir), "s.mrxs".into())
}

const SLIDE_ID: &str = "c0ffee";

/// 2 x 2 camera images of 4 x 4 (level 0, 8 x 8: images 0 and 1 in Data0000, 2 and 3 in
/// Data0001) and one image of level 1 (4 x 4, Data0001).
fn build(o: &Opts) -> Built {
    let mut data = vec![Vec::new(), Vec::new()];
    let mut add = |file: usize, bytes: Vec<u8>| -> (i32, i32) {
        let off = data[file].len() as i32;
        data[file].extend_from_slice(&bytes);
        (off, bytes.len() as i32)
    };
    let mut l0 = Vec::new();
    for img in 0..4 {
        let file = img / 2;
        let (offset, len) = add(file, bmp(0, img, 4, 4));
        l0.push(Rec {
            idx: img as i32,
            file: file as i32,
            offset,
            len,
        });
    }
    if o.duplicate {
        let (offset, len) = add(0, bmp(0, 1, 4, 4));
        l0.push(Rec {
            idx: 3,
            file: 0,
            offset,
            len,
        });
    }
    let (offset, len) = add(1, bmp(1, 0, 4, 4));
    let l1 = vec![Rec {
        idx: 0,
        file: 1,
        offset,
        len,
    }];
    // non-hierarchical items: (offset, size, file)
    let mut nonhier = Vec::new();
    let mut nonhier_ini = Vec::new();
    if let Some(pos) = &o.positions {
        let buf: Vec<u8> = pos
            .iter()
            .flat_map(|&(f, x, y)| {
                std::iter::once(f)
                    .chain(x.to_le_bytes())
                    .chain(y.to_le_bytes())
            })
            .collect();
        let (off, len) = add(0, buf);
        nonhier.push((off, len, 0));
        nonhier_ini.push(("VIMSLIDE_POSITION_BUFFER", vec!["default"]));
    }
    if o.with_macro {
        let (off, len) = add(0, MACRO_JPEG.to_vec());
        nonhier.push((off, len, 0));
        // a label record past the end of its data file
        nonhier.push((1 << 30, 100, 0));
        nonhier_ini.push((
            "Scan data layer",
            vec!["ScanDataLayer_SlideThumbnail", "ScanDataLayer_SlideBarcode"],
        ));
    }

    let id = o.id.unwrap_or(SLIDE_ID);
    let mut ix = b"01.02".to_vec();
    ix.extend_from_slice(id.as_bytes());
    let hier_ptr = ix.len();
    let nonhier_ptr = hier_ptr + 4;
    ix.extend_from_slice(&[0; 8]);
    let p = |ix: &mut Vec<u8>, at: usize, v: usize| {
        ix[at..at + 4].copy_from_slice(&(v as i32).to_le_bytes());
    };
    let hier = ix.len();
    p(&mut ix, hier_ptr, hier);
    ix.extend_from_slice(&[0; 8]);
    let mut slots = Vec::new();
    let mut pages = Vec::new();
    for (k, recs) in [l0, l1].iter().enumerate() {
        let slot = ix.len();
        p(&mut ix, hier + 4 * k, slot);
        slots.push(slot);
        ix.extend_from_slice(&[0; 8]);
        let page = ix.len();
        p(&mut ix, slot + 4, page);
        let parts: Vec<&[Rec]> = if o.two_pages && k == 0 {
            vec![&recs[..1], &recs[1..]]
        } else {
            vec![&recs[..]]
        };
        for (i, part) in parts.iter().enumerate() {
            pages.push(ix.len());
            ix.extend_from_slice(&(part.len() as i32).to_le_bytes());
            ix.extend_from_slice(&i32::from(i + 1 < parts.len()).to_le_bytes());
            for r in *part {
                for v in [r.idx, r.offset, r.len, r.file] {
                    ix.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
    }
    let nh = ix.len();
    p(&mut ix, nonhier_ptr, nh);
    ix.extend(vec![0; 4 * nonhier.len()]);
    let mut items = Vec::new();
    for (r, &(off, size, file)) in nonhier.iter().enumerate() {
        let head = ix.len();
        p(&mut ix, nh + 4 * r, head);
        ix.extend_from_slice(&[0; 4]);
        ix.extend_from_slice(&((head + 8) as i32).to_le_bytes());
        items.push(head + 8);
        for v in [1, 0, 0, 0, off, size, file] {
            ix.extend_from_slice(&v.to_le_bytes());
        }
    }

    let kv = |v: &[(&str, &str)]| -> Vec<(String, String)> {
        v.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let level = |concat: &str| {
        kv(&[
            ("IMAGE_FORMAT", "BMP24"),
            ("IMAGE_FILL_COLOR_BGR", &0x102030.to_string()),
            ("DIGITIZER_WIDTH", "4"),
            ("DIGITIZER_HEIGHT", "4"),
            ("OVERLAP_X", "0"),
            ("OVERLAP_Y", "0"),
            ("MICROMETER_PER_PIXEL_X", "0.25"),
            ("MICROMETER_PER_PIXEL_Y", "0.5"),
            ("IMAGE_CONCAT_FACTOR", concat),
        ])
    };
    let mut hierarchical = kv(&[
        ("HIER_COUNT", "1"),
        ("HIER_0_NAME", "Slide zoom level"),
        ("HIER_0_COUNT", "2"),
        ("HIER_0_VAL_0", "ZoomLevel_0"),
        ("HIER_0_VAL_0_SECTION", "LAYER_0_LEVEL_0_SECTION"),
        ("HIER_0_VAL_1", "ZoomLevel_1"),
        ("HIER_0_VAL_1_SECTION", "LAYER_0_LEVEL_1_SECTION"),
        ("NONHIER_COUNT", &nonhier_ini.len().to_string()),
        ("INDEXFILE", "Index.dat"),
    ]);
    for (i, (name, vals)) in nonhier_ini.iter().enumerate() {
        hierarchical.push((format!("NONHIER_{i}_NAME"), name.to_string()));
        hierarchical.push((format!("NONHIER_{i}_COUNT"), vals.len().to_string()));
        for (j, v) in vals.iter().enumerate() {
            hierarchical.push((format!("NONHIER_{i}_VAL_{j}"), v.to_string()));
        }
    }
    Built {
        ini: vec![
            (
                "GENERAL".into(),
                kv(&[
                    ("SLIDE_VERSION", "1.9"),
                    ("SLIDE_ID", id),
                    ("IMAGENUMBER_X", "2"),
                    ("IMAGENUMBER_Y", "2"),
                    ("OBJECTIVE_MAGNIFICATION", "20"),
                ]),
            ),
            ("HIERARCHICAL".into(), hierarchical),
            (
                "DATAFILE".into(),
                kv(&[
                    ("FILE_COUNT", "2"),
                    ("FILE_0", "Data0000.dat"),
                    ("FILE_1", "Data0001.dat"),
                ]),
            ),
            ("LAYER_0_LEVEL_0_SECTION".into(), level("0")),
            ("LAYER_0_LEVEL_1_SECTION".into(), level("1")),
        ],
        index: ix,
        data,
        at: Fields {
            hier_ptr,
            nonhier_ptr,
            slots,
            pages,
            items,
        },
    }
}

/// Camera positions on the grid: what the slide places without a position buffer.
fn grid_positions() -> Opts {
    Opts {
        positions: Some(vec![(1, 0, 0), (1, 4, 0), (1, 0, 4), (1, 4, 4)]),
        ..Default::default()
    }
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

/// Level 0 of [`build`]: image `row * 2 + col` at (4 col, 4 row).
fn l0(x: i64, y: i64) -> [u8; 3] {
    if !(0..8).contains(&x) || !(0..8).contains(&y) {
        return BG;
    }
    mpx(
        0,
        (y / 4 * 2 + x / 4) as usize,
        (x % 4) as u32,
        (y % 4) as u32,
    )
}

fn l1(x: i64, y: i64) -> [u8; 3] {
    if !(0..4).contains(&x) || !(0..4).contains(&y) {
        return BG;
    }
    mpx(1, 0, x as u32, y as u32)
}

fn open_err(p: impl Into<Location>) -> Error {
    match Slide::open(p) {
        Ok(_) => panic!("opened"),
        Err(e) => e,
    }
}

/// A damaged file (`Error::Corrupt`).
fn assert_corrupt(e: &Error) {
    assert!(matches!(e, Error::Corrupt(_)), "{e}");
    assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
}

#[test]
fn levels_pixels_and_properties() {
    let dir = TempDir::new("mrxs-base");
    let b = build(&Opts::default());
    let p = b.write(&dir);
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.container(), Container::Mirax);
    let l: Vec<_> = s
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width))
        .collect();
    assert_eq!(l, [(8, 8, 1.0, 4), (4, 4, 2.0, 4)]);
    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "mirax");
    assert_eq!(props["openslide.mpp-x"], "0.25");
    assert_eq!(props["openslide.mpp-y"], "0.5");
    assert_eq!(props["openslide.objective-power"], "20");
    assert_eq!(props["openslide.background-color"], "302010");
    assert_eq!(props["mirax.GENERAL.SLIDE_ID"], SLIDE_ID);
    check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
    check(&s.read_region(1, 0, 0, 4, 4).unwrap(), 0, 0, l1);
    assert!(s.associated_images().is_empty());
    // the same files given by the application: a directory in memory
    let mem = Slide::open(b.in_memory()).unwrap();
    assert_eq!(mem.levels(), s.levels());
    assert_eq!(mem.properties(), s.properties());
    check(&mem.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
    check(&mem.read_region(1, 0, 0, 4, 4).unwrap(), 0, 0, l1);
}

/// Regions of level 0 at its edges: exact edge, one past, straddling, far away.
#[rstest]
#[case::last_pixel(7, 7, 1, 1)]
#[case::one_past(8, 8, 1, 1)]
#[case::straddling(-3, 5, 6, 6)]
#[case::four_images(3, 3, 2, 2)]
#[case::far_away(i64::MAX - 4, 0, 4, 4)]
#[case::far_negative(i64::MIN, i64::MIN, 3, 3)]
fn regions_at_the_edges(#[case] x: i64, #[case] y: i64, #[case] w: u32, #[case] h: u32) {
    let dir = TempDir::new("mrxs-edges");
    let s = Slide::open(build(&Opts::default()).write(&dir)).unwrap();
    check(&s.read_region(0, x, y, w, h).unwrap(), x, y, l0);
}

/// Records in two pages linked by `next`; a second record for one image cell replaces the
/// first.
#[rstest]
#[case::two_pages(Opts { two_pages: true, ..Default::default() })]
#[case::duplicate(Opts { duplicate: true, ..Default::default() })]
fn linked_pages_and_replaced_records(#[case] o: Opts) {
    let dir = TempDir::new("mrxs-pages");
    let s = Slide::open(build(&o).write(&dir)).unwrap();
    let img = s.read_region(0, 0, 0, 8, 8).unwrap();
    check(&img, 0, 0, |x, y| {
        if o.duplicate && x >= 4 && y >= 4 {
            mpx(0, 1, (x % 4) as u32, (y % 4) as u32)
        } else {
            l0(x, y)
        }
    });
}

/// Camera positions from VIMSLIDE_POSITION_BUFFER: image 1 two pixels further right (a gap of
/// background), image 3 one pixel up (over image 1's bottom row). Level 1 is cut into its 2 x 2
/// pixel pieces, each placed at its camera position halved.
#[test]
fn camera_positions_place_the_images() {
    let o = Opts {
        positions: Some(vec![(1, 0, 0), (1, 6, 0), (1, 0, 4), (1, 4, 3)]),
        ..Default::default()
    };
    let dir = TempDir::new("mrxs-positions");
    let s = Slide::open(build(&o).write(&dir)).unwrap();
    let img = s.read_region(0, 0, 0, 8, 8).unwrap();
    let place = |x: i64, y: i64| -> [u8; 3] {
        // painted in (row, col) order: image 3 (row 1) over image 1 (row 0)
        let inside = |ox: i64, oy: i64| (ox..ox + 4).contains(&x) && (oy..oy + 4).contains(&y);
        for (img, ox, oy) in [(3usize, 4, 3), (2, 0, 4), (1, 6, 0), (0, 0, 0)] {
            if inside(ox, oy) {
                return mpx(0, img, (x - ox) as u32, (y - oy) as u32);
            }
        }
        BG
    };
    check(&img, 0, 0, place);
    // level 1: the piece of camera 1 (source x 2..4, y 0..2) at (3, 0)
    let img = s.read_region(1, 0, 0, 4, 4).unwrap();
    assert_eq!(at(&img, 3, 0), mpx(1, 0, 2, 0));
    assert_eq!(at(&img, 0, 0), mpx(1, 0, 0, 0));
}

/// Position buffers that cannot be right fail the open cleanly.
#[rstest]
#[case::bad_flag(vec![(2, 0, 0), (1, 4, 0), (1, 0, 4), (1, 4, 4)], "position flag")]
#[case::too_short(vec![(1, 0, 0), (1, 4, 0), (1, 0, 4)], "position buffer")]
#[case::too_long(vec![(1, 0, 0); 5], "position buffer")]
// a zero size
#[case::empty(vec![], "position buffer")]
#[timeout(Duration::from_secs(30))]
fn bad_position_buffers_are_refused(#[case] pos: Vec<(u8, i32, i32)>, #[case] what: &str) {
    let dir = TempDir::new("mrxs-badpos");
    let o = Opts {
        positions: Some(pos),
        ..Default::default()
    };
    let e = open_err(build(&o).write(&dir));
    assert_corrupt(&e);
    assert!(e.to_string().contains(what), "{e}");
}

/// The macro from the Scan data layer; a label record past the end of its data file is listed
/// and fails alone when read.
#[test]
fn associated_images_fail_alone() {
    let dir = TempDir::new("mrxs-assoc");
    let s = Slide::open(
        build(&Opts {
            with_macro: true,
            ..Default::default()
        })
        .write(&dir),
    )
    .unwrap();
    let mut names = s.associated_images();
    names.sort();
    assert_eq!(names, ["label", "macro"]);
    let m = s.read_associated_image("macro").unwrap();
    assert_eq!((m.width, m.height), (24, 16));
    // the text names the range and the file's size, found by the read (an associated image
    // is sized by its read), every time
    for _ in 0..2 {
        let e = s.read_associated_image("label").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
        assert!(
            e.to_string().contains("outside a blob of 1026 bytes"),
            "{e}"
        );
    }
    assert!(matches!(
        s.read_associated_image("thumbnail"),
        Err(Error::NoAssociatedImage(_))
    ));
    check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
}

/// A 3 x 2 RGB PNG of [`mpx`] (level 7, image 0).
fn png_macro() -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, 3, 2);
    e.set_color(png::ColorType::Rgb);
    let mut wr = e.write_header().unwrap();
    let px: Vec<u8> = (0..2)
        .flat_map(|y| (0..3).flat_map(move |x| mpx(7, 0, x, y)))
        .collect();
    wr.write_image_data(&px).unwrap();
    wr.finish().unwrap();
    out
}

/// The macro's `THUMBNAIL_IMAGE_TYPE` names its codec, as `IMAGE_FORMAT` does a level's: a PNG
/// or BMP macro is decoded as one, not as a JPEG; a type lamelle does not decode fails the
/// macro's reads alone (Unsupported). No section or no type: JPEG, as before.
#[rstest]
#[case::jpeg(Some("JPEG"), None)]
#[case::absent(None, None)]
#[case::png(Some("PNG"), Some(png_macro()))]
#[case::bmp(Some("BMP24"), Some(bmp(7, 0, 3, 2)))]
#[case::gif(Some("GIF"), None)]
#[case::bmp_type_of_a_jpeg(Some("BMP24"), None)]
fn associated_images_decoded_as_their_type(
    #[case] typ: Option<&str>,
    #[case] image: Option<Vec<u8>>,
) {
    let dir = TempDir::new("mrxs-assoc-type");
    let mut b = build(&Opts {
        with_macro: true,
        ..Default::default()
    });
    if let Some(typ) = typ {
        b.set(
            "HIERARCHICAL",
            "NONHIER_0_VAL_0_SECTION",
            Some("NONHIER_0_VAL_0_SECTION"),
        );
        b.set("NONHIER_0_VAL_0_SECTION", "THUMBNAIL_IMAGE_TYPE", Some(typ));
    }
    if let Some(img) = &image {
        // the macro's item points to the image, appended to Data0000
        let (off, len) = (b.data[0].len() as i32, img.len() as i32);
        b.data[0].extend_from_slice(img);
        let item = b.at.items[0];
        b.patch(item + 16, off);
        b.patch(item + 20, len);
    }
    let s = Slide::open(b.write(&dir)).unwrap();
    let mut names = s.associated_images();
    names.sort();
    assert_eq!(names, ["label", "macro"]);
    let got = s.read_associated_image("macro");
    match (typ, &image) {
        (Some("JPEG") | None, _) => {
            let m = got.unwrap();
            assert_eq!((m.width, m.height), (24, 16));
        }
        (Some("GIF"), _) => {
            let e = got.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");
            assert!(e.to_string().contains("image format GIF"), "{e}");
        }
        // a JPEG behind a BMP type: refused from its header
        (Some(_), None) => {
            let e = got.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
            assert!(e.to_string().contains("BMP"), "{e}");
        }
        (Some(_), Some(_)) => {
            let m = got.unwrap();
            assert_eq!((m.width, m.height), (3, 2));
            for y in 0..2 {
                for x in 0..3 {
                    assert_eq!(at(&m, x, y), mpx(7, 0, x, y), "({x}, {y})");
                }
            }
        }
    }
    // the levels read as ever
    check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
}

/// Pointers of `Index.dat` that are negative (or past its end) fail the open cleanly: they
/// are offsets into the file, read as i32.
#[rstest]
#[case::hier_minus_one("hier", -1)]
#[case::hier_min("hier", i32::MIN)]
#[case::hier_past_the_end("hier", i32::MAX)]
#[case::nonhier_minus_one("nonhier", -1)]
#[case::nonhier_past_the_end("nonhier", i32::MAX)]
#[case::slot_minus_one("slot", -1)]
#[case::slot_past_the_end("slot", i32::MAX)]
#[case::page_minus_one("page", -1)]
#[case::page_minus_eight("page", -8)]
#[case::page_past_the_end("page", i32::MAX)]
// a pointer to itself: the slot is read where the level table is
#[case::slot_at_the_table("slot", -2)]
#[timeout(Duration::from_secs(30))]
fn negative_index_pointers_fail_cleanly(#[case] which: &str, #[case] v: i32) {
    // a positions layer: the non-hierarchical pointer is followed
    let mut b = build(&grid_positions());
    let at = match which {
        "hier" => b.at.hier_ptr,
        "nonhier" => b.at.nonhier_ptr,
        // the level table follows the two root pointers
        "slot" => b.at.hier_ptr + 8,
        _ => b.at.slots[0] + 4,
    };
    let v = if v == -2 { at as i32 } else { v };
    b.patch(at, v);
    let dir = TempDir::new("mrxs-negative");
    let p = b.write(&dir);
    let e = open_err(&p);
    assert_corrupt(&e);
}

/// A page with a huge record count: the records past the end of `Index.dat` fail the open,
/// no allocation or loop is sized by the count.
#[rstest]
#[timeout(Duration::from_secs(30))]
fn a_page_count_past_the_index_fails_cleanly() {
    let mut b = build(&Opts::default());
    let page = b.at.pages[0];
    b.patch(page, i32::MAX);
    let dir = TempDir::new("mrxs-count");
    let e = open_err(b.write(&dir));
    assert_corrupt(&e);
    assert!(e.to_string().contains("truncated"), "{e}");
}

/// Records whose fields are out of range fail the open: negative, a data file past FILE_COUNT,
/// an image index outside the grid or not on the level's grid.
/// Fields: 0 image index, 1 offset, 2 length, 3 data file; page 1 is level 1's.
#[rstest]
#[case::negative_offset(0, 1, -1, "bad record")]
#[case::negative_length(0, 2, -1, "bad record")]
#[case::file_past_count(0, 3, 2, "bad record")]
#[case::file_max(0, 3, i32::MAX, "bad record")]
#[case::idx_past_grid(0, 0, 4, "bad image index")]
#[case::idx_max(0, 0, i32::MAX, "bad image index")]
#[case::idx_negative(0, 0, -1, "bad record")]
#[case::idx_off_the_level_grid(1, 0, 1, "bad image index")]
#[timeout(Duration::from_secs(30))]
fn bad_records_are_refused(
    #[case] page: usize,
    #[case] field: usize,
    #[case] v: i32,
    #[case] what: &str,
) {
    let mut b = build(&Opts::default());
    let rec = b.at.pages[page] + 8;
    b.patch(rec + 4 * field, v);
    let dir = TempDir::new("mrxs-badrec");
    let e = open_err(b.write(&dir));
    assert_corrupt(&e);
    assert!(e.to_string().contains(what), "{e}");
}

/// Five images a row in photos of two: the fifth column is part of no whole photo, so no camera
/// position places it. It is not drawn, above all not at the position of the first photo of the
/// next row.
#[test]
fn images_past_the_last_whole_photo_are_not_placed() {
    let mut b = build(&Opts {
        positions: Some(vec![(1, 0, 0), (1, 8, 0), (1, 0, 8), (1, 8, 8)]),
        ..Default::default()
    });
    b.set("GENERAL", "IMAGENUMBER_X", Some("5"));
    b.set("GENERAL", "IMAGENUMBER_Y", Some("4"));
    b.set("GENERAL", "CameraImageDivisionsPerSide", Some("2"));
    // the record of image 3 of the first row becomes that of image 4, the fifth
    b.patch(b.at.pages[0] + 8 + 3 * 16, 4);
    let dir = TempDir::new("mrxs-partial-photo");
    let s = Slide::open(b.write(&dir)).unwrap();
    let img = s.read_region(0, 0, 0, 16, 16).unwrap();
    check(&img, 0, 0, |x, y| {
        if x < 12 && y < 4 {
            mpx(0, (x / 4) as usize, (x % 4) as u32, y as u32)
        } else {
            BG
        }
    });
}

/// Values of `Slidedat.ini` out of range, missing or of the wrong type fail the open with the
/// key named.
#[rstest]
#[case::no_slide_id("GENERAL", "SLIDE_ID", None, "SLIDE_ID missing")]
#[case::zero_images("GENERAL", "IMAGENUMBER_X", Some("0"), "IMAGENUMBER_X = 0")]
#[case::negative_images("GENERAL", "IMAGENUMBER_Y", Some("-2"), "IMAGENUMBER_Y = -2")]
#[case::huge_images("GENERAL", "IMAGENUMBER_X", Some("9999999999"), "IMAGENUMBER_X")]
#[case::images_i32_max("GENERAL", "IMAGENUMBER_Y", Some("2147483647"), "IMAGENUMBER_Y")]
#[case::not_a_number("GENERAL", "IMAGENUMBER_X", Some("two"), "not an integer")]
#[case::divisions_zero("GENERAL", "CameraImageDivisionsPerSide", Some("0"), "image grid")]
#[case::divisions_text("GENERAL", "CameraImageDivisionsPerSide", Some("x"), "divisions")]
#[case::divisions_u32_max(
    "GENERAL",
    "CameraImageDivisionsPerSide",
    Some("4294967295"),
    "image grid"
)]
#[case::not_zoom_level("HIERARCHICAL", "HIER_0_NAME", Some("Other"), "HIER_0")]
#[case::too_many_levels("HIERARCHICAL", "HIER_0_COUNT", Some("33"), "HIER_0_COUNT")]
#[case::levels_u64_max(
    "HIERARCHICAL",
    "HIER_0_COUNT",
    Some("18446744073709551615"),
    "HIER_0_COUNT"
)]
#[case::level_section_missing("HIERARCHICAL", "HIER_0_VAL_1_SECTION", None, "HIER_0_VAL_1_SECTION")]
#[case::negative_files("DATAFILE", "FILE_COUNT", Some("-1"), "FILE_COUNT")]
#[case::files_u32_max("DATAFILE", "FILE_COUNT", Some("4294967295"), "FILE_COUNT")]
#[case::file_name_missing("DATAFILE", "FILE_1", None, "FILE_1 missing")]
#[case::concat_negative("LAYER_0_LEVEL_1_SECTION", "IMAGE_CONCAT_FACTOR", Some("-1"), "CONCAT")]
#[case::concat_overflow("LAYER_0_LEVEL_1_SECTION", "IMAGE_CONCAT_FACTOR", Some("31"), "CONCAT")]
#[case::concat_i32_max(
    "LAYER_0_LEVEL_1_SECTION",
    "IMAGE_CONCAT_FACTOR",
    Some("2147483647"),
    "CONCAT"
)]
#[case::second_level_concat_zero(
    "LAYER_0_LEVEL_1_SECTION",
    "IMAGE_CONCAT_FACTOR",
    Some("0"),
    "CONCAT"
)]
#[case::digitizer_zero(
    "LAYER_0_LEVEL_0_SECTION",
    "DIGITIZER_WIDTH",
    Some("0"),
    "DIGITIZER_WIDTH"
)]
#[case::digitizer_huge(
    "LAYER_0_LEVEL_0_SECTION",
    "DIGITIZER_HEIGHT",
    Some("70000"),
    "DIGITIZER_HEIGHT"
)]
#[case::digitizer_u32_max(
    "LAYER_0_LEVEL_0_SECTION",
    "DIGITIZER_WIDTH",
    Some("4294967295"),
    "DIGITIZER_WIDTH"
)]
#[case::overlap_text("LAYER_0_LEVEL_0_SECTION", "OVERLAP_X", Some("a"), "not a number")]
#[case::nonhier_too_many("HIERARCHICAL", "NONHIER_COUNT", Some("5000"), "NONHIER_COUNT")]
#[case::nonhier_u64_max(
    "HIERARCHICAL",
    "NONHIER_COUNT",
    Some("18446744073709551615"),
    "NONHIER_COUNT"
)]
#[case::nonhier_name_missing("HIERARCHICAL", "NONHIER_COUNT", Some("1"), "NONHIER_0_NAME")]
#[timeout(Duration::from_secs(30))]
fn slidedat_values_are_checked(
    #[case] group: &str,
    #[case] key: &str,
    #[case] v: Option<&str>,
    #[case] what: &str,
) {
    let mut b = build(&Opts::default());
    b.set(group, key, v);
    let dir = TempDir::new("mrxs-ini");
    let e = open_err(b.write(&dir));
    assert_corrupt(&e);
    assert!(e.to_string().contains(what), "{e}");
}

/// Concatenation factors whose sum passes an `i64` are refused as too large.
#[test]
fn concatenation_factors_do_not_overflow() {
    let mut b = build(&Opts::default());
    b.set("LAYER_0_LEVEL_0_SECTION", "IMAGE_CONCAT_FACTOR", Some("1"));
    b.set(
        "LAYER_0_LEVEL_1_SECTION",
        "IMAGE_CONCAT_FACTOR",
        Some("9223372036854775807"),
    );
    let dir = TempDir::new("mrxs-concat");
    let e = open_err(b.write(&dir));
    assert_corrupt(&e);
    assert!(e.to_string().contains("CONCAT"), "{e}");
}

/// A layer of u32::MAX values: refused before a value is looked up.
#[rstest]
#[timeout(Duration::from_secs(30))]
fn a_layer_of_u32_max_values_is_refused() {
    let mut b = build(&Opts::default());
    b.set("HIERARCHICAL", "NONHIER_COUNT", Some("1"));
    b.set("HIERARCHICAL", "NONHIER_0_NAME", Some("Scan data layer"));
    b.set("HIERARCHICAL", "NONHIER_0_COUNT", Some("4294967295"));
    let dir = TempDir::new("mrxs-layer");
    let e = open_err(b.write(&dir));
    assert_corrupt(&e);
    assert!(e.to_string().contains("NONHIER_0_COUNT"), "{e}");
}

/// An image format MIRAX writers do not use is unsupported, not corrupt.
#[test]
fn unknown_image_formats_are_unsupported() {
    let mut b = build(&Opts::default());
    b.set("LAYER_0_LEVEL_0_SECTION", "IMAGE_FORMAT", Some("JPEG2000"));
    let dir = TempDir::new("mrxs-format");
    let e = open_err(b.write(&dir));
    assert!(matches!(e, Error::Unsupported { .. }), "{e}");
}

/// A byte order mark, comments, spaces around `=`, LF line ends and a non-ASCII SLIDE_ID (as
/// UTF-8 in `Index.dat` too): the slide opens and reads.
#[test]
fn slidedat_syntax_variants() {
    let id = "lamé-✓";
    let b = build(&Opts {
        id: Some(id),
        ..Default::default()
    });
    let dir = TempDir::new("mrxs-syntax");
    let p = b.write(&dir);
    let text = b
        .ini_text()
        .replace("\r\n", "\n")
        .replace("FILE_COUNT=", "FILE_COUNT = ")
        .replace("[DATAFILE]", "; a comment\n# another\n[DATAFILE]");
    std::fs::write(
        dir.0.join("s/Slidedat.ini"),
        format!("\u{feff}{text}").as_bytes(),
    )
    .unwrap();
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.properties()["mirax.GENERAL.SLIDE_ID"], id);
    check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
}

/// `Index.dat` of another slide (header not matching SLIDE_ID), or cut in its header: refused.
#[rstest]
#[case::other_slide(|ix: &mut Vec<u8>| ix[5] = b'X')]
#[case::cut_in_header(|ix: &mut Vec<u8>| ix.truncate(7))]
#[case::cut_after_header(|ix: &mut Vec<u8>| ix.truncate(5 + SLIDE_ID.len() + 2))]
#[case::empty(|ix: &mut Vec<u8>| ix.clear())]
#[timeout(Duration::from_secs(30))]
fn index_headers_are_checked(#[case] f: fn(&mut Vec<u8>)) {
    let mut b = build(&Opts::default());
    f(&mut b.index);
    let dir = TempDir::new("mrxs-index");
    let e = open_err(b.write(&dir));
    assert_corrupt(&e);
}

/// A `Slidedat.ini` over 1 MiB is refused before it is parsed.
#[rstest]
#[timeout(Duration::from_secs(30))]
fn slidedat_over_a_mebibyte_is_refused() {
    let b = build(&Opts::default());
    let dir = TempDir::new("mrxs-big");
    let p = b.write(&dir);
    let mut text = b.ini_text();
    text.push_str(&format!("[PAD]\r\nX={}\r\n", "x".repeat(1 << 20)));
    std::fs::write(dir.0.join("s/Slidedat.ini"), text).unwrap();
    let e = open_err(&p);
    assert!(e.to_string().contains("more than"), "{e}");
}

/// Data file and index names leading out of the slide directory are refused at open.
#[rstest]
#[case::parent_data("DATAFILE", "FILE_0", "../Data0000.dat")]
#[case::absolute_data("DATAFILE", "FILE_1", "/etc/passwd")]
#[case::subdir_data("DATAFILE", "FILE_1", "sub/Data0001.dat")]
#[case::backslash_data("DATAFILE", "FILE_1", "..\\Data0001.dat")]
#[case::dotdot_data("DATAFILE", "FILE_0", "..")]
#[case::parent_index("HIERARCHICAL", "INDEXFILE", "../Index.dat")]
#[case::empty_index("HIERARCHICAL", "INDEXFILE", "")]
fn names_out_of_the_slide_are_refused(#[case] group: &str, #[case] key: &str, #[case] v: &str) {
    let mut b = build(&Opts::default());
    b.set(group, key, Some(v));
    let dir = TempDir::new("mrxs-traversal");
    let p = b.write(&dir);
    // what a traversal would reach, valid
    std::fs::write(dir.0.join("Data0000.dat"), &b.data[0]).unwrap();
    std::fs::write(dir.0.join("Index.dat"), &b.index).unwrap();
    let e = open_err(&p);
    assert_corrupt(&e);
    assert!(e.to_string().contains("outside the slide"), "{e}");
}

/// A data file missing: its images fail as not found (one of the slide's files does not exist),
/// the images of the other data file read, before and after the failures; opened anew once the
/// file is there, the slide reads whole.
#[test]
fn a_missing_data_file_fails_its_images_only() {
    let b = build(&Opts::default());
    let dir = TempDir::new("mrxs-missing");
    let p = b.write(&dir);
    std::fs::remove_file(dir.0.join("s/Data0001.dat")).unwrap();
    let s = Slide::open(&p).unwrap();
    check(&s.read_region(0, 0, 0, 8, 4).unwrap(), 0, 0, l0);
    for _ in 0..2 {
        for (level, y, w) in [(0, 4, 8), (1, 0, 4)] {
            let e = s.read_region(level, 0, y, w, 4).unwrap_err();
            // the text names the file
            assert_eq!(e.kind(), ErrorKind::NotFound, "{e}");
            assert!(e.to_string().starts_with("not found: "), "{e}");
            assert!(e.to_string().ends_with("Data0001.dat"), "{e}");
        }
    }
    check(&s.read_region(0, 0, 0, 8, 4).unwrap(), 0, 0, l0);
    std::fs::write(dir.0.join("s/Data0001.dat"), &b.data[1]).unwrap();
    let s = Slide::open(&p).unwrap();
    check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
    check(&s.read_region(1, 0, 0, 4, 4).unwrap(), 0, 0, l1);
}

/// A data file cut in its second image, and an image of the wrong size: those images fail,
/// cleanly and every time; the others read.
#[rstest]
#[case::cut(|d: &mut Vec<Vec<u8>>| { let n = d[0].len(); d[0].truncate(n - 5) }, None)]
#[case::wrong_size(|d: &mut Vec<Vec<u8>>| {
    let (b, n) = (bmp(0, 1, 2, 4), bmp(0, 1, 4, 4).len());
    let start = d[0].len() - n;
    d[0][start..start + b.len()].copy_from_slice(&b);
}, Some("BMP decode error: BMP: 2x4 24 bpp, expected 4x4 24 bpp"))]
fn a_bad_image_fails_alone(#[case] f: fn(&mut Vec<Vec<u8>>), #[case] what: Option<&str>) {
    let mut b = build(&Opts::default());
    // image 1 is the last of Data0000
    f(&mut b.data);
    let dir = TempDir::new("mrxs-badimg");
    let s = Slide::open(b.write(&dir)).unwrap();
    for _ in 0..2 {
        let e = s.read_region(0, 4, 0, 4, 4).unwrap_err();
        match what {
            // the expected text, the chunk added after it
            Some(what) => assert!(e.to_string().starts_with(what), "{e}"),
            // the expected text: "corrupt file: <dir>/s/Data0000.dat: read of 102 bytes at 102 past
            // the end (199 bytes)"
            None => {
                assert!(matches!(e, Error::Corrupt(_)), "{e}");
                assert_eq!(
                    e.to_string(),
                    "corrupt file: range 102..204 outside blob 3 of 199 bytes"
                );
            }
        }
    }
    for (x, y) in [(0, 0), (0, 4), (4, 4)] {
        check(&s.read_region(0, x, y, 4, 4).unwrap(), x, y, l0);
    }
    check(&s.read_region(1, 0, 0, 4, 4).unwrap(), 0, 0, l1);
}

/// A data file replaced by a link to a file outside the slide (holding the right bytes): its
/// images are not read through the link; the other file's are.
#[test]
fn data_files_are_not_read_through_links() {
    let b = build(&Opts::default());
    let dir = TempDir::new("mrxs-link");
    let p = b.write(&dir);
    let outside = dir.0.join("outside.dat");
    std::fs::write(&outside, &b.data[1]).unwrap();
    std::fs::remove_file(dir.0.join("s/Data0001.dat")).unwrap();
    if !symlink_file(&outside, &dir.0.join("s/Data0001.dat")) {
        return;
    }
    let s = Slide::open(&p).unwrap();
    check(&s.read_region(0, 0, 0, 8, 4).unwrap(), 0, 0, l0);
    for (level, y, w) in [(0, 4, 8), (1, 0, 4)] {
        let e = s.read_region(level, 0, y, w, 4).unwrap_err();
        // the link is not followed (O_NOFOLLOW: ELOOP, its number differs between systems;
        // Windows opens the link itself, which is not a regular file)
        let refused = if cfg!(windows) {
            "not a regular file"
        } else {
            "Too many levels of symbolic links"
        };
        assert!(e.to_string().contains(refused), "{e}");
    }
}

/// A data file replaced after the slide was opened (same size, other pixels): the slide keeps
/// reading the file it opened, so its images read the opened pixels. The untouched file's images
/// read too.
#[test]
fn a_data_file_changed_after_open_is_refused() {
    let b = build(&Opts::default());
    let dir = TempDir::new("mrxs-changed");
    let p = b.write(&dir);
    let s = Slide::open(&p).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let mut other = b.data[1].clone();
    for v in other.iter_mut().skip(60).step_by(7) {
        *v ^= 0x55;
    }
    // a new file in its place (a rewrite in place would change the mapped bytes under the
    // reader, which slide files must not do while open)
    let new = dir.0.join("s/Data0001.dat.new");
    std::fs::write(&new, &other).unwrap();
    std::fs::rename(&new, dir.0.join("s/Data0001.dat")).unwrap();
    check(&s.read_region(0, 0, 0, 8, 4).unwrap(), 0, 0, l0);
    check(&s.read_region(0, 0, 4, 8, 4).unwrap(), 0, 4, l0);
    check(&s.read_region(1, 0, 0, 4, 4).unwrap(), 0, 0, l1);
}

/// A directory in memory counting the opens of each file.
struct Opens {
    dir: MemDir,
    opened: std::sync::Mutex<Vec<String>>,
}

impl Opens {
    fn new(b: &Built) -> Arc<Opens> {
        let mut dir = MemDir::new();
        for (n, bytes) in b.files() {
            dir = dir.with(&n, bytes).unwrap();
        }
        Arc::new(Opens {
            dir,
            opened: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// The data files opened so far, sorted, each once per open.
    fn data(&self) -> Vec<String> {
        let mut d: Vec<String> = self
            .opened
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains("/Data"))
            .cloned()
            .collect();
        d.sort();
        d
    }
}

impl crate::Dir for Opens {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<Arc<dyn Blob>>> {
        self.opened.lock().unwrap().push(path.to_string());
        self.dir.open(path)
    }

    fn list<'a>(
        &'a self,
        path: &'a str,
        max: usize,
    ) -> BoxFut<'a, crate::Result<Vec<crate::Entry>>> {
        self.dir.list(path, max)
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<bool>> {
        self.dir.is_dir(path)
    }
}

/// The open opens no data file but the one holding the camera positions:
/// a data file is opened by the first read that needs it, once, then read as any file.
#[test]
fn data_files_are_opened_by_their_first_read() {
    let b = build(&grid_positions());
    let dir = Opens::new(&b);
    let s = Slide::open(Location::Dir(dir.clone(), "s.mrxs".into())).unwrap();
    // the position buffer is in Data0000
    assert_eq!(dir.data(), ["s/Data0000.dat"]);
    // images 2 and 3 of level 0, the image of level 1: Data0001
    for _ in 0..2 {
        check(&s.read_region(0, 0, 4, 8, 4).unwrap(), 0, 4, l0);
        check(&s.read_region(1, 0, 0, 4, 4).unwrap(), 0, 0, l1);
    }
    assert_eq!(dir.data(), ["s/Data0000.dat", "s/Data0001.dat"]);

    let b = build(&Opts::default());
    let dir = Opens::new(&b);
    let s = Slide::open(Location::Dir(dir.clone(), "s.mrxs".into())).unwrap();
    assert!(dir.data().is_empty(), "{:?}", dir.data());
    check(&s.read_region(0, 0, 0, 8, 4).unwrap(), 0, 0, l0);
    assert_eq!(dir.data(), ["s/Data0000.dat"]);
}

/// A data file missing or cut, opened later than the open: the open succeeds, the reads of
/// its images fail (as not found, or as corrupt, every time), the others read (on every
/// storage).
#[rstest]
#[case::missing(true)]
#[case::cut(false)]
fn a_bad_data_file_fails_the_reads_that_need_it(#[case] missing: bool) {
    let b = build(&Opts::default());
    let mut files = b.files();
    files.retain(|(n, _)| !(missing && n == "s/Data0001.dat"));
    if let Some((_, d)) = files.iter_mut().find(|(n, _)| n == "s/Data0001.dat") {
        d.truncate(10);
    }
    let s = Slide::open(mem_dir(files)).unwrap();
    for _ in 0..2 {
        check(&s.read_region(0, 0, 0, 8, 4).unwrap(), 0, 0, l0);
        for (level, y, w) in [(0, 4, 8), (1, 0, 4)] {
            let e = s.read_region(level, 0, y, w, 4).unwrap_err();
            let want = if missing {
                ErrorKind::NotFound
            } else {
                ErrorKind::BadInput
            };
            assert_eq!(e.kind(), want, "{e}");
            if missing {
                assert!(e.to_string().ends_with("Data0001.dat"), "{e}");
            }
        }
    }
}

/// The requests of an open on a store: `Slidedat.ini`, `Index.dat`, the data file of the
/// camera positions (none of the other data files), and the `.mrxs` file, which every open
/// opens rather than trust its name. `Slidedat.ini` is opened once, by the probe. The first
/// read of an image opens its data file: one request more, then none for that file. The
/// associated images cost the open nothing: they are sized by their first read.
#[cfg(feature = "object-store")]
#[rstest]
#[case::grid(|| build(&Opts::default()), 2)]
#[case::positions(|| build(&grid_positions()), 3)]
#[case::macro_and_label(|| build(&Opts { with_macro: true, ..Default::default() }), 2)]
#[case::macro_apart(macro_apart, 2)]
fn an_open_on_a_store_requests_no_data_file(#[case] built: fn() -> Built, #[case] gold: u64) {
    use crate::store::faulty::{Faulty, counted, engine_over};

    let b = built();
    let store = Faulty::new();
    for (n, mut bytes) in b.files() {
        // a `.mrxs` of some bytes, as a real one: an empty object costs the store a HEAD more
        if n == "s.mrxs" {
            bytes = b"[GENERAL]".to_vec();
        }
        store.put(&n, bytes);
    }
    let e = engine_over("mrxs-open", Arc::clone(&store), counted());
    let requests = || store.all_gets() + store.heads();
    let s = Slide(
        e.open(Location::Url("mem://mrxs-open/s.mrxs".into()))
            .unwrap(),
    );
    // the recorded counts of these files through a counting `ObjectStore`, the `.mrxs` file
    // one more
    assert_eq!(requests(), gold + 1);
    // Data0000 opened by this read when it was not by the open, Data0001 by the next
    let before = requests();
    check(&s.read_region(0, 0, 0, 8, 4).unwrap(), 0, 0, l0);
    let first = requests() - before;
    assert!(first <= 1, "{first}");
    check(&s.read_region(0, 0, 4, 8, 4).unwrap(), 0, 4, l0);
    assert_eq!(requests() - before - first, 1);
    // the macro, sized by its read: one request when its own file is opened by it, none in a file
    // opened already; the label, past the end of its file, fails each read with no request
    let listed: Vec<_> =
        s.0.associated()
            .iter()
            .map(|a| (a.width, a.height))
            .collect();
    assert!(listed.iter().all(|&wh| wh == (0, 0)), "{listed:?}");
    if !listed.is_empty() {
        for pass in 0..2 {
            let before = requests();
            let m = s.read_associated_image("macro").unwrap();
            assert_eq!((m.width, m.height), (24, 16));
            let apart = b.data.len() == 3;
            assert_eq!(
                requests() - before,
                u64::from(apart && pass == 0),
                "pass {pass}"
            );
            let before = requests();
            let e = s.read_associated_image("label").unwrap_err();
            assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
            assert_eq!(requests(), before);
        }
    }
}

// --- the open ---

fn bounds(extent: Option<(i64, i64, i64, i64)>) -> Vec<String> {
    let mut props = Properties::new();
    set_bounds(&mut props, extent, 1000, 800);
    ["x", "y", "width", "height"]
        .iter()
        .filter_map(|k| props.get(&format!("openslide.bounds-{k}")).cloned())
        .collect()
}

#[test]
fn bounds_are_the_painted_tiles() {
    // the whole level: no properties
    assert!(bounds(Some((0, 0, 1000, 800))).is_empty());
    // tiles past the level are clipped to it
    assert_eq!(bounds(Some((10, -4, 1200, 300))), ["10", "0", "990", "300"]);
    // no tiles: all zero
    assert_eq!(bounds(None), ["0", "0", "0", "0"]);
}

#[rstest]
#[case::inside(Some((10, 20, 30, 40)), &["10", "20", "20", "20"])]
#[case::one_pixel(Some((999, 799, 1000, 800)), &["999", "799", "1", "1"])]
#[case::far_left(Some((i64::MIN, i64::MIN, -5, -5)), &["0", "0", "0", "0"])]
#[case::far_right(Some((2000, 0, i64::MAX, 800)), &["2000", "0", "0", "800"])]
#[case::covering(Some((i64::MIN, i64::MIN, i64::MAX, i64::MAX)), &[])]
#[case::inverted(Some((500, 500, 100, 100)), &["500", "500", "0", "0"])]
fn bounds_at_the_limits(#[case] extent: Option<(i64, i64, i64, i64)>, #[case] want: &[&str]) {
    assert_eq!(bounds(extent), want);
}

#[rstest]
#[case::inside(&[1, 2, 3, 4, 5], 1, Ok(0x0504_0302))]
#[case::exact(&[1, 2, 3, 4], 0, Ok(0x0403_0201))]
#[case::minus_one(&[0xff; 4], 0, Ok(-1))]
#[case::one_short(&[1, 2, 3, 4], 1, Err(()))]
#[case::at_the_end(&[1, 2, 3, 4], 4, Err(()))]
#[case::empty(&[], 0, Err(()))]
#[case::offset_max(&[1, 2, 3, 4], usize::MAX, Err(()))]
fn index_integers(#[case] b: &[u8], #[case] off: usize, #[case] want: Result<i32, ()>) {
    match want {
        Ok(v) => assert_eq!(i32_at(b, off).unwrap(), v),
        Err(()) => assert_eq!(
            i32_at(b, off).unwrap_err().to_string(),
            "corrupt file: MRXS: Index.dat truncated"
        ),
    }
}

/// A slide of 2 x 1 camera images of 4 x 4 pixels, one level, no data file and no tile:
/// `Slidedat.ini` with the level's section given, and `Index.dat`; opened from memory.
fn open_with(level: &str) -> crate::Result<crate::api::Slide> {
    let ini = format!(
        "[GENERAL]\nSLIDE_ID=abc\nIMAGENUMBER_X=2\nIMAGENUMBER_Y=1\n\
         [HIERARCHICAL]\nHIER_0_NAME=Slide zoom level\nHIER_0_COUNT=1\n\
         HIER_0_VAL_0_SECTION=L0\nINDEXFILE=Index.dat\nNONHIER_COUNT=0\n\
         [DATAFILE]\nFILE_COUNT=0\n\
         [L0]\nIMAGE_CONCAT_FACTOR=0\nIMAGE_FORMAT=JPEG\nIMAGE_FILL_COLOR_BGR=0\n\
         DIGITIZER_WIDTH=4\nDIGITIZER_HEIGHT=4\n{level}"
    );
    // header, level list at 16 (slot at 20: list head 0, page at 28), empty page
    let mut ix = b"01.02abc".to_vec();
    for v in [16i32, 0, 20, 0, 28, 0, 0] {
        ix.extend_from_slice(&v.to_le_bytes());
    }
    engine().open(mem_dir(vec![
        ("s.mrxs".into(), Vec::new()),
        ("s/Slidedat.ini".into(), ini.into_bytes()),
        ("s/Index.dat".into(), ix),
    ]))
}

const FINE: &str =
    "OVERLAP_X=0\nOVERLAP_Y=0\nMICROMETER_PER_PIXEL_X=0.25\nMICROMETER_PER_PIXEL_Y=0.5\n";

#[test]
fn a_slide_without_tiles() {
    let o = open_with(FINE).unwrap();
    assert_eq!((o.levels()[0].width, o.levels()[0].height), (8, 4));
    assert_eq!(o.properties()["openslide.mpp-x"], "0.25");
    assert_eq!(o.properties()["openslide.bounds-width"], "0");
}

/// Overlaps make the level size: (4 - overlap) per image boundary, the last image whole.
#[rstest]
#[case::none("0", 8)]
#[case::one_pixel("1", 7)]
#[case::fraction("0.5", 7)]
#[case::whole_image("4", 4)]
#[case::negative("-2", 10)]
#[case::minus_a_whole_image("-4", 12)]
fn overlaps(#[case] x: &str, #[case] width: u64) {
    let o = open_with(&FINE.replace("OVERLAP_X=0", &format!("OVERLAP_X={x}"))).unwrap();
    assert_eq!(o.levels()[0].width, width);
}

/// Overlaps that are not sizes: refused, as any value out of range.
#[rstest]
#[case::minus_infinity("-inf")]
#[case::minus_huge("-1e300")]
#[case::infinity("inf")]
#[case::huge("1e300")]
#[case::nan("NaN")]
// just past an image, either way: the bound
#[case::past_the_image("4.5")]
#[case::past_minus_the_image("-4.5")]
#[timeout(Duration::from_secs(30))]
fn overlaps_out_of_range(#[case] x: &str) {
    let r = open_with(&FINE.replace("OVERLAP_X=0", &format!("OVERLAP_X={x}")));
    let e = r.err().expect("opened");
    assert_corrupt(&e);
}

/// Pixel sizes that are not sizes: no `openslide.mpp-*`.
#[rstest]
#[case::nan("NaN")]
#[case::infinity("inf")]
#[case::negative("-0.25")]
#[case::zero("0")]
fn pixel_sizes_out_of_range(#[case] mpp: &str) {
    let o = open_with(&FINE.replace(
        "MICROMETER_PER_PIXEL_X=0.25",
        &format!("MICROMETER_PER_PIXEL_X={mpp}"),
    ))
    .unwrap();
    assert_eq!(o.properties().get("openslide.mpp-x"), None);
}

// --- hostile input ---

/// `Slidedat.ini` cut at every byte: the open fails cleanly, unless only the line end of the
/// last value is cut.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn slidedat_cut_anywhere_fails_cleanly() {
    let b = build(&grid_positions());
    let text = b.ini_text().into_bytes();
    let e = engine();
    for cut in 0..text.len() {
        let mut files = b.files();
        files[1].1.truncate(cut);
        match e.open(mem_dir(files)) {
            Ok(_) => assert!(cut >= text.len() - 2, "cut at {cut}: opened"),
            Err(err) => assert_corrupt(&err),
        }
    }
}

/// `Index.dat` cut at every byte (every structure boundary among them): the open fails
/// cleanly, every field is needed.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn index_cut_anywhere_fails_cleanly() {
    let b = build(&grid_positions());
    let e = engine();
    for cut in 0..b.index.len() {
        let mut files = b.files();
        files[2].1.truncate(cut);
        match e.open(mem_dir(files)) {
            Ok(_) => panic!("cut at {cut}: opened"),
            Err(err) => assert_corrupt(&err),
        }
    }
}

/// An `Index.dat` cut where only the label's item is: the label is left out, the slide opens.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn an_index_cut_in_an_optional_item_drops_it() {
    let b = build(&Opts {
        with_macro: true,
        ..Default::default()
    });
    let label = b.at.items[1];
    let e = engine();
    for cut in label..b.index.len() {
        let mut files = b.files();
        files[2].1.truncate(cut);
        let s = e.open(mem_dir(files)).unwrap();
        let names: Vec<_> = s.associated().iter().map(|a| a.name.clone()).collect();
        assert_eq!(names, ["macro"], "cut at {cut}");
    }
}

/// The fields of the position buffer's item at the limits: an offset or size of i32::MAX, a
/// negative one, a zero size, a file past the count.
#[rstest]
#[case::offset_max(16, i32::MAX, "past the end")]
#[case::size_max(20, i32::MAX, "position buffer")]
#[case::size_zero(20, 0, "position buffer")]
#[case::size_negative(20, -1, "non-hierarchical item")]
#[case::file_max(24, i32::MAX, "non-hierarchical item")]
#[case::count_zero(0, 0, "empty non-hierarchical page")]
#[timeout(Duration::from_secs(30))]
fn position_items_at_the_limits(#[case] field: usize, #[case] v: i32, #[case] what: &str) {
    let mut b = build(&grid_positions());
    b.patch(b.at.items[0] + field, v);
    let e = open_err(b.in_memory());
    assert_corrupt(&e);
    assert!(e.to_string().contains(what), "{e}");
}

/// Level-0 records of image 1 at the limits: an offset or size of i32::MAX, a size of zero.
/// The slide opens (the records are not read at open); the image fails alone when read,
/// cleanly and without an allocation of its size; the others read.
#[rstest]
#[case::offset_max(1, i32::MAX)]
#[case::size_max(2, i32::MAX)]
#[case::size_zero(2, 0)]
#[timeout(Duration::from_secs(30))]
fn records_at_the_limits_fail_their_image(#[case] field: usize, #[case] v: i32) {
    let mut b = build(&Opts::default());
    b.patch(b.at.pages[0] + 8 + 16 + 4 * field, v);
    let s = Slide::open(b.in_memory()).unwrap();
    for _ in 0..2 {
        let e = s.read_region(0, 4, 0, 4, 4).unwrap_err();
        assert!(
            matches!(e.kind(), ErrorKind::BadInput | ErrorKind::Caller),
            "{e}"
        );
    }
    for (x, y) in [(0, 0), (0, 4), (4, 4)] {
        check(&s.read_region(0, x, y, 4, 4).unwrap(), x, y, l0);
    }
}

/// Files of zero bytes: `Slidedat.ini` or `Index.dat` empty fail the open; an empty data file
/// fails its images only.
#[rstest]
#[case::slidedat(1, false)]
#[case::index(2, false)]
#[case::data(4, true)]
#[timeout(Duration::from_secs(30))]
fn empty_files(#[case] which: usize, #[case] opens: bool) {
    let b = build(&Opts::default());
    let mut files = b.files();
    files[which].1.clear();
    let r = Slide::open(mem_dir(files));
    if !opens {
        assert_corrupt(&r.err().expect("opened"));
        return;
    }
    let s = r.unwrap();
    check(&s.read_region(0, 0, 0, 8, 4).unwrap(), 0, 0, l0);
    let e = s.read_region(0, 0, 4, 8, 4).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
}

/// Slides damaged at random (a few bytes changed in a file, or a file cut), opened and read
/// at every level: errors, never panics.
#[rstest]
#[timeout(Duration::from_secs(300))]
fn damaged_slides_fail_cleanly(#[values(false, true)] positions: bool) {
    let o = Opts {
        with_macro: true,
        ..if positions {
            grid_positions()
        } else {
            Opts::default()
        }
    };
    let files = build(&o).files();
    let files: Vec<(&str, Vec<u8>)> = files.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    crate::formats::restart_damage::run(&files, "s.mrxs", 1 << 12, 600, 0x3d1d_5eed);
}

/// A blob that answers every read through `get` (nothing at hand) and fails, or answers one
/// byte short, at read number `fail_at` of the slide's blobs.
struct FaultBlob {
    bytes: MemBlob,
    calls: Arc<AtomicUsize>,
    fail_at: usize,
    short: bool,
}

impl Blob for FaultBlob {
    fn len(&self) -> u64 {
        self.bytes.len()
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, _: std::ops::Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(
        &'a self,
        ranges: &'a [std::ops::Range<u64>],
        why: Access,
    ) -> BoxFut<'a, crate::Result<Vec<Bytes>>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if n == self.fail_at && !self.short {
                return Err(Error::Storage(StorageError::of(
                    StorageClass::Server,
                    "fault",
                )));
            }
            let mut got = self.bytes.get(ranges, why).await?;
            if n == self.fail_at
                && let Some(b) = got.first_mut()
            {
                *b = b.slice(..b.len().saturating_sub(1));
            }
            Ok(got)
        })
    }
}

/// An error (or a short answer) at each read of an open, in turn: the open returns an error or
/// a slide whose reads return errors or pixels, never a panic. An error of the store comes back
/// as one (retryable), not as another error.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn a_fault_at_each_read_of_the_open(#[values(false, true)] short: bool) {
    let b = build(&Opts {
        with_macro: true,
        ..grid_positions()
    });
    let mut reads_at_open = None;
    for fail_at in 0..1000 {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut dir = MemDir::new();
        for (n, bytes) in b.files() {
            let blob = FaultBlob {
                bytes: MemBlob::new(bytes),
                calls: Arc::clone(&calls),
                fail_at,
                short,
            };
            dir.insert(&n, Arc::new(blob)).unwrap();
        }
        let r = engine().open(Location::Dir(Arc::new(dir), "s.mrxs".into()));
        let at_open = calls.load(Ordering::SeqCst);
        match r {
            Err(e) if short => assert!(
                matches!(e.kind(), ErrorKind::BadInput | ErrorKind::Retryable),
                "read {fail_at}: {e}"
            ),
            Err(e) => assert_eq!(e.kind(), ErrorKind::Retryable, "read {fail_at}: {e}"),
            Ok(s) => {
                for l in 0..s.levels().len() {
                    let _ = s.read(crate::ReadRequest::at_level(l, 0, 0, 8, 8));
                }
                for a in s.associated().to_vec() {
                    let _ = s.read_associated(&a.name);
                }
            }
        }
        if at_open <= fail_at {
            reads_at_open = Some(at_open);
            break;
        }
    }
    let n = reads_at_open.expect("an open of fewer than 1000 reads");
    assert!(n >= 3, "{n} reads at open");
}

// --- against the golden tables ---

/// Every level, its geometry, the properties, the associated images and windows of every
/// level, cold and warm, equal to the recorded answers (errors where they fail); from files, a
/// directory in memory and, with the feature, from a store.
#[rstest]
#[case::plain(Opts::default())]
#[case::positions(Opts { positions: Some(vec![(1, 0, 0), (1, 6, 0), (1, 0, 4), (1, 4, 3)]), ..Default::default() })]
#[case::macro_and_label(Opts { with_macro: true, ..Default::default() })]
#[case::two_pages(Opts { two_pages: true, ..Default::default() })]
#[case::duplicate(Opts { duplicate: true, ..Default::default() })]
fn reads_as_recorded(#[case] o: Opts) {
    let d = TempDir::new("mrxs-golden");
    let b = build(&o);
    let p = b.write(&d);
    same_as_recorded(&p, &d, &b);
}

/// The macro in a data file of its own, whole or damaged (not a JPEG, its header cut, its
/// file cut short of it): the same sizes, pixels and failures as recorded, from files,
/// memory and a store; the open succeeds and lists it, a damaged one fails each read.
#[rstest]
#[case::whole(None)]
#[case::not_a_jpeg(Some(Damage::Garbage))]
#[case::header_cut(Some(Damage::Header))]
#[case::file_cut(Some(Damage::File))]
fn associated_images_read_as_recorded(#[case] damage: Option<Damage>) {
    let d = TempDir::new("mrxs-golden-assoc");
    let mut b = macro_apart();
    match damage {
        None => {}
        Some(Damage::Garbage) => b.data[2].iter_mut().for_each(|v| *v = 0x5a),
        Some(Damage::Header) => b.data[2].truncate(40),
        Some(Damage::File) => b.data[2] = Vec::new(),
    }
    let p = b.write(&d);
    if damage.is_some() {
        let s = engine().open(&p).unwrap();
        for _ in 0..2 {
            let e = s.read_associated("macro").unwrap_err();
            assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
        }
        check(&Slide(s).read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
    }
    same_as_recorded(&p, &d, &b);
}

#[derive(Clone, Copy)]
enum Damage {
    Garbage,
    Header,
    File,
}

/// A data file missing: the same pixels and the same failures as recorded.
#[test]
fn a_missing_data_file_reads_as_recorded() {
    let d = TempDir::new("mrxs-golden-missing");
    let mut b = build(&Opts::default());
    let p = b.write(&d);
    std::fs::remove_file(d.0.join("s/Data0001.dat")).unwrap();
    b.data.pop();
    same_as_recorded(&p, &d, &b);
}

fn same_as_recorded(p: &Path, d: &TempDir, b: &Built) {
    golden_summary!("mrxs", p);
    let gold = golden!("mrxs", p).unwrap();
    let opened = vec![
        ("file", engine().open(p).unwrap()),
        ("memory", engine().open(b.in_memory()).unwrap()),
    ];
    #[cfg(feature = "object-store")]
    let opened = {
        let mut opened = opened;
        let e = engine();
        let loc = in_store(&e, d);
        opened.push(("store", e.open(loc).unwrap()));
        opened
    };
    #[cfg(not(feature = "object-store"))]
    let _ = d;
    for (how, s) in opened {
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
        let mut names: Vec<String> = s.associated().iter().map(|a| a.name.clone()).collect();
        let mut gold_names = gold.associated_images().to_vec();
        names.sort();
        gold_names.sort();
        assert_eq!(names, gold_names, "{how}");
        // listed with no size: sized by the read
        for a in s.associated() {
            assert_eq!((a.width, a.height), (0, 0), "{how} {}", a.name);
        }
        for n in &names {
            match (s.read_associated(n), gold.read_associated_image(n)) {
                (Ok(a), Ok(b)) => {
                    assert_eq!((a.width(), a.height()), (b.width, b.height), "{how} {n}");
                    assert!(a.as_bytes() == b.data, "{how} {n}");
                }
                (Err(_), Err(_)) => {}
                (a, b) => panic!("{how} {n}: {:?} vs {:?}", a.err(), b.err()),
            }
        }
        for pass in ["cold", "warm"] {
            for (l, &(w, h, ..)) in want.iter().enumerate() {
                let (w, h) = (w as i64, h as i64);
                for (x, y, rw, rh) in [
                    (0, 0, w as u32, h as u32),
                    (-3, -5, 20, 30),
                    (w / 2 - 3, h / 2 - 1, 5, 3),
                    (w - 2, h - 2, 5, 5),
                    (0, 0, w as u32, (h / 2) as u32),
                ] {
                    let got = s.read(crate::ReadRequest::at_level(l, x, y, rw, rh));
                    let want = gold.read_region(l, x, y, rw, rh);
                    let what = format!("{how} {pass} level {l} window {x},{y} {rw}x{rh}");
                    match (got, want) {
                        (Ok(a), Ok(b)) => assert!(a.as_bytes() == b.data, "{what}"),
                        (Err(_), Err(_)) => {}
                        (a, b) => panic!("{what}: {:?} vs {:?}", a.err(), b.err()),
                    }
                }
            }
        }
    }
}

/// The files of `d` (its subdirectories too) in a new store in memory on `engine`; the
/// location of `s.mrxs`.
#[cfg(feature = "object-store")]
fn in_store(engine: &Engine, d: &TempDir) -> Location {
    in_store_under(engine, d, "")
}

/// [`in_store`], every name under `prefix` (empty, or ending with `/`).
#[cfg(feature = "object-store")]
fn in_store_under(engine: &Engine, d: &TempDir, prefix: &str) -> Location {
    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    use crate::core::task::block_on;

    fn walk(root: &Path, at: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for f in std::fs::read_dir(at).unwrap() {
            let f = f.unwrap().path();
            if f.is_dir() {
                walk(root, &f, out);
            } else {
                let name = f.strip_prefix(root).unwrap().to_str().unwrap().to_string();
                out.push((name, std::fs::read(&f).unwrap()));
            }
        }
    }
    let mut files = Vec::new();
    walk(&d.0, &d.0, &mut files);
    let mem = Arc::new(InMemory::new());
    for (name, bytes) in files {
        let name = format!("{prefix}{name}");
        block_on(mem.put(&ObjPath::from(name.as_str()), bytes.into())).unwrap();
    }
    let store: Arc<dyn ObjectStore> = mem;
    let host = format!("mem://mrxs-{}", d.0.file_name().unwrap().to_str().unwrap());
    let host = host.replace(['_', '.'], "-").to_lowercase();
    engine.remotes().with_client(&host, store).unwrap();
    Location::Url(format!("{host}/{prefix}s.mrxs"))
}

// --- data files that fail to open, hostile counts, paint order, paths ---

/// Camera images meeting across a diagonal: image 1 (column 1, row 0) and image 2 (column 0,
/// row 1) overlap, where painting by (row, column) and by (column, row) differ: the recorded
/// pixels.
#[test]
fn a_diagonal_overlap_reads_as_recorded() {
    let o = Opts {
        positions: Some(vec![(1, 0, 0), (1, 3, 1), (1, 1, 3), (1, 4, 4)]),
        ..Default::default()
    };
    let d = TempDir::new("mrxs-diagonal");
    let b = build(&o);
    let p = b.write(&d);
    same_as_recorded(&p, &d, &b);
    // image 2, painted after image 1, is on top where they overlap
    let s = Slide::open(&p).unwrap();
    let img = s.read_region(0, 3, 3, 1, 1).unwrap();
    assert_eq!(at(&img, 0, 0), mpx(0, 2, 2, 0));
}

/// A slide in a subdirectory of its directory in memory, and under a prefix of a store: the
/// data files opened on their first read are found beside it, not at the top.
#[test]
fn a_slide_in_a_subdirectory_reads_its_data_files() {
    let b = build(&Opts::default());
    let mut dir = MemDir::new();
    for (n, bytes) in b.files() {
        dir = dir.with(&format!("a/b/{n}"), bytes).unwrap();
    }
    let in_memory = Slide::open(Location::Dir(Arc::new(dir), "a/b/s.mrxs".into())).unwrap();
    #[cfg(feature = "object-store")]
    let in_store = {
        let d = TempDir::new("mrxs-prefix");
        b.write(&d);
        let e = engine();
        let loc = in_store_under(&e, &d, "a/b/");
        Some(Slide(e.open(loc).unwrap()))
    };
    #[cfg(not(feature = "object-store"))]
    let in_store = None;
    for s in std::iter::once(in_memory).chain(in_store) {
        check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
        check(&s.read_region(1, 0, 0, 4, 4).unwrap(), 0, 0, l1);
    }
}

/// The slide with the macro in a data file of its own, `Data0002.dat`, which no level reads
/// (as real slides keep macro, label and thumbnail apart).
fn macro_apart() -> Built {
    let mut b = build(&Opts {
        with_macro: true,
        ..Default::default()
    });
    b.data.push(MACRO_JPEG.to_vec());
    b.set("DATAFILE", "FILE_COUNT", Some("3"));
    b.set("DATAFILE", "FILE_2", Some("Data0002.dat"));
    let item = b.at.items[0];
    b.patch(item + 16, 0);
    b.patch(item + 24, 2);
    b
}

/// The macro in a data file no level reads: that file is opened for it, from files and from
/// memory.
#[test]
fn an_associated_image_in_a_file_of_its_own() {
    let b = macro_apart();
    let d = TempDir::new("mrxs-macro-apart");
    for loc in [Location::from(&b.write(&d)), b.in_memory()] {
        let s = Slide::open(loc).unwrap();
        let m = s.read_associated_image("macro").unwrap();
        assert_eq!((m.width, m.height), (24, 16));
        check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
    }
}

/// The macro's data file missing: the slide opens and lists the macro, whose read fails
/// naming the file; from files (opened at the open: a file that did not open is listed as
/// damaged) and from memory (opened by the macro's first read: not found, as a level's read of
/// a missing data file).
#[test]
fn an_associated_image_in_a_missing_file_fails_alone() {
    let b = macro_apart();
    let d = TempDir::new("mrxs-macro-missing");
    let p = b.write(&d);
    std::fs::remove_file(d.0.join("s/Data0002.dat")).unwrap();
    let mut files = b.files();
    files.retain(|(n, _)| n != "s/Data0002.dat");
    for (loc, kind) in [
        (Location::from(&p), ErrorKind::BadInput),
        (mem_dir(files), ErrorKind::NotFound),
    ] {
        let s = Slide::open(loc).unwrap();
        let mut names = s.associated_images();
        names.sort();
        assert_eq!(names, ["label", "macro"]);
        let e = s.read_associated_image("macro").unwrap_err();
        assert_eq!(e.kind(), kind, "{e}");
        assert!(e.to_string().contains("not found: "), "{e}");
        assert!(e.to_string().ends_with("Data0002.dat"), "{e}");
        check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
    }
}

/// Two opens of a slide on a store whose data files are not opened yet: their versions are
/// unknown, so each open is a slide of its own. Two opens of a local slide share one.
#[cfg(feature = "object-store")]
#[test]
fn a_store_slide_with_unopened_data_files_has_an_identity_of_its_own() {
    let b = build(&Opts::default());
    let d = TempDir::new("mrxs-identity");
    let p = b.write(&d);
    let e = engine();
    let loc = in_store(&e, &d);
    let one = e.open(loc.clone()).unwrap();
    let two = e.open(loc).unwrap();
    assert_ne!(one.state().id, two.state().id);
    let one = e.open(&p).unwrap();
    let two = e.open(&p).unwrap();
    assert_eq!(one.state().id, two.state().id);
}

/// Every awaited request of the open counts against `open_requests`, the opens of local data
/// files too: under each bound the open fails as past it, or the slide reads whole.
#[test]
fn the_opens_of_data_files_count_against_open_requests() {
    let b = build(&Opts::default());
    let d = TempDir::new("mrxs-requests");
    let p = b.write(&d);
    let mut needed = None;
    for max in 1..64 {
        let opts = crate::OpenOptions::default().with_limits(crate::Limits {
            open_requests: max,
            ..crate::Limits::DEFAULT
        });
        match engine().open_with(&p, opts) {
            Ok(s) => {
                let s = Slide(s);
                check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
                check(&s.read_region(1, 0, 0, 4, 4).unwrap(), 0, 0, l1);
                needed.get_or_insert(max);
            }
            Err(e) => {
                assert!(needed.is_none(), "{max}: {e}");
                assert!(matches!(e, Error::LimitExceeded { .. }), "{max}: {e}");
            }
        }
    }
    // the main file, `Slidedat.ini`, `Index.dat` and the two data files at least
    assert!(needed.expect("opened within 63 requests") >= 5);
}

/// The extension in any case.
#[test]
fn an_upper_case_extension_is_mirax() {
    let b = build(&Opts::default());
    let mut dir = MemDir::new();
    for (n, bytes) in b.files() {
        let n = if n == "s.mrxs" {
            "s.MRXS".to_string()
        } else {
            n
        };
        dir = dir.with(&n, bytes).unwrap();
    }
    let s = Slide::open(Location::Dir(Arc::new(dir), "s.MRXS".into())).unwrap();
    assert_eq!(s.container(), Container::Mirax);
    check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
}

/// The position buffer is an image of the slide: past `tile_bytes`, the open fails before
/// reading it.
#[rstest]
#[case::past(35, false)]
#[case::at(36, true)]
fn a_position_buffer_past_tile_bytes_is_refused(#[case] tile_bytes: u64, #[case] opens: bool) {
    let b = build(&grid_positions());
    let d = TempDir::new("mrxs-pos-limit");
    let p = b.write(&d);
    let opts = crate::OpenOptions::default().with_limits(crate::Limits {
        tile_bytes: ByteSize::bytes(tile_bytes),
        ..crate::Limits::DEFAULT
    });
    match engine().open_with(&p, opts) {
        Ok(_) => assert!(opens),
        Err(e) => {
            assert!(!opens, "{e}");
            assert!(e.to_string().contains("image of 36 bytes"), "{e}");
        }
    }
}

/// A directory in memory whose opens of `s/Data0001.dat` are counted, the first `fail` of them
/// failing with `how`.
struct Flaky {
    dir: MemDir,
    fail: AtomicUsize,
    how: fn() -> Error,
    opens: AtomicUsize,
}

impl crate::Dir for Flaky {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<Arc<dyn Blob>>> {
        if path == "s/Data0001.dat" {
            self.opens.fetch_add(1, Ordering::SeqCst);
            let left = self.fail.load(Ordering::SeqCst);
            if left > 0 {
                self.fail.store(left - 1, Ordering::SeqCst);
                let e = (self.how)();
                return Box::pin(async move { Err(e) });
            }
        }
        self.dir.open(path)
    }

    fn list<'a>(
        &'a self,
        path: &'a str,
        max: usize,
    ) -> BoxFut<'a, crate::Result<Vec<crate::Entry>>> {
        self.dir.list(path, max)
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<bool>> {
        self.dir.is_dir(path)
    }
}

/// No file descriptor left (EMFILE): a passing failure.
fn no_descriptor() -> Error {
    Error::Io(std::io::Error::from_raw_os_error(24))
}

fn not_there() -> Error {
    Error::not_found("s/Data0001.dat")
}

fn damaged() -> Error {
    crate::core::error::corrupt(crate::core::error::CorruptKind::Other, "damaged")
}

/// A local data file that fails to open for a passing reason at the open (no file descriptor
/// left, an I/O error of the disk): the open succeeds, and each read of its images opens it
/// again, until it opens; its failures are I/O errors, not a damaged
/// file. A missing or damaged file is not opened again: its reads fail every time.
#[rstest]
#[case::passing_once(no_descriptor, 1, None)]
#[case::passing_twice(no_descriptor, 2, None)]
#[case::missing(not_there, usize::MAX, Some(ErrorKind::NotFound))]
#[case::damaged(damaged, usize::MAX, Some(ErrorKind::BadInput))]
fn a_local_data_file_that_did_not_open_is_tried_again(
    #[case] how: fn() -> Error,
    #[case] fail: usize,
    #[case] kept: Option<ErrorKind>,
) {
    use crate::core::task::block_on;

    let b = build(&Opts::default());
    let mut dir = MemDir::new();
    for (n, bytes) in b.files() {
        dir = dir.with(&n, bytes).unwrap();
    }
    let flaky = Arc::new(Flaky {
        dir,
        fail: AtomicUsize::new(fail),
        how,
        opens: AtomicUsize::new(0),
    });
    let s = Slide(block_on(engine().open_as_local(flaky.clone(), "s.mrxs")).unwrap());
    // local data files are opened at the open
    assert_eq!(flaky.opens.load(Ordering::SeqCst), 1);
    match kept {
        None => {
            for _ in 1..fail {
                let e = s.read_region(0, 0, 4, 8, 4).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::Retryable, "{e}");
                assert!(e.to_string().contains("Too many open files"), "{e}");
            }
            check(&s.read_region(0, 0, 4, 8, 4).unwrap(), 0, 4, l0);
            check(&s.read_region(1, 0, 0, 4, 4).unwrap(), 0, 0, l1);
            assert_eq!(flaky.opens.load(Ordering::SeqCst), fail + 1);
        }
        Some(kind) => {
            for _ in 0..3 {
                let e = s.read_region(0, 0, 4, 8, 4).unwrap_err();
                assert_eq!(e.kind(), kind, "{e}");
            }
            assert_eq!(flaky.opens.load(Ordering::SeqCst), 1);
        }
    }
    check(&s.read_region(0, 0, 0, 8, 4).unwrap(), 0, 0, l0);
}

/// The process's peak resident memory, MiB (Linux).
#[cfg(target_os = "linux")]
fn peak_mib() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    let l = s.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    l.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() / 1024
}

/// Layers of many values named by a small `Slidedat.ini` (256 layers of 65,536 values, 2^24 in
/// all, from 13 KB): refused before a value is looked up, in little memory. Every value of a
/// layer is a line of the file or empty; a string of each would take 400 MiB and 5 s.
/// Values up to the size of the file still open.
#[rstest]
#[case::refused(256, 65_536, false)]
#[case::within(1, 64, true)]
#[timeout(Duration::from_secs(60))]
fn layer_values_are_bounded_by_the_slidedat(
    #[case] layers: usize,
    #[case] values: usize,
    #[case] opens: bool,
) {
    let mut b = build(&Opts::default());
    b.set("HIERARCHICAL", "NONHIER_COUNT", Some(&layers.to_string()));
    for i in 0..layers {
        b.set(
            "HIERARCHICAL",
            &format!("NONHIER_{i}_NAME"),
            Some(&format!("layer {i}")),
        );
        b.set(
            "HIERARCHICAL",
            &format!("NONHIER_{i}_COUNT"),
            Some(&values.to_string()),
        );
    }
    #[cfg(target_os = "linux")]
    let before = peak_mib();
    let got = Slide::open(b.in_memory());
    #[cfg(target_os = "linux")]
    {
        let grew = peak_mib().saturating_sub(before);
        assert!(grew < 64, "{grew} MiB");
    }
    match got {
        Ok(s) => {
            assert!(opens);
            check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
        }
        Err(e) => {
            assert!(!opens, "{e}");
            assert_corrupt(&e);
            assert!(e.to_string().contains("non-hierarchical values"), "{e}");
        }
    }
}

/// Levels whose slots point at one page of `Index.dat`: its records are placed at each, so
/// the records of all levels are at most what the file holds (16 bytes each). A small page
/// shared opens; a page of 4,096 records shared by both levels is refused, where placing
/// every copy would cost 17 s and 814 MiB (31 levels on one page of 2^20 records).
#[rstest]
#[case::small(1, true)]
#[case::past_the_file(4096, false)]
#[timeout(Duration::from_secs(60))]
fn records_of_all_levels_are_bounded_by_the_index(#[case] records: usize, #[case] opens: bool) {
    let mut b = build(&Opts::default());
    // level 1's page is the last of the file: one record of image 0, in Data0001
    let page = *b.at.pages.last().unwrap();
    let rec = b.index[page + 8..page + 24].to_vec();
    assert_eq!(b.index.len(), page + 24);
    for _ in 1..records {
        b.index.extend_from_slice(&rec);
    }
    b.patch(page, records as i32);
    // level 0's slot is level 1's
    let hier = i32_at(&b.index, b.at.hier_ptr).unwrap() as usize;
    let slot = b.at.slots[1] as i32;
    b.patch(hier, slot);
    match Slide::open(b.in_memory()) {
        Ok(s) => {
            assert!(opens);
            // level 0: level 1's image at (0, 0)
            let want = |x: i64, y: i64| -> [u8; 3] {
                if (0..4).contains(&x) && (0..4).contains(&y) {
                    mpx(1, 0, x as u32, y as u32)
                } else {
                    BG
                }
            };
            check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, want);
            check(&s.read_region(1, 0, 0, 4, 4).unwrap(), 0, 0, l1);
        }
        Err(e) => {
            assert!(!opens, "{e}");
            assert_corrupt(&e);
            assert!(e.to_string().contains("records"), "{e}");
        }
    }
}

/// The bound of the layer values is the size of `Slidedat.ini` itself: a layer of as many values
/// as the file has bytes opens, one more is refused. The file is padded to 20 KB so that the
/// count is in range (at most 2^16) and its five digits keep the size the same.
#[rstest]
#[case::at_the_size(0, true)]
#[case::one_past(1, false)]
#[timeout(Duration::from_secs(60))]
fn layer_values_are_bounded_at_the_slidedat_size(#[case] past: usize, #[case] opens: bool) {
    let mut b = build(&Opts::default());
    for i in 0..200 {
        b.set("PADDING", &format!("KEY_{i:03}"), Some(&"x".repeat(90)));
    }
    b.set("HIERARCHICAL", "NONHIER_COUNT", Some("1"));
    b.set("HIERARCHICAL", "NONHIER_0_NAME", Some("layer"));
    b.set("HIERARCHICAL", "NONHIER_0_COUNT", Some("00000"));
    let size = b.ini_text().len();
    assert!((10_000..65_536).contains(&size), "{size}");
    b.set(
        "HIERARCHICAL",
        "NONHIER_0_COUNT",
        Some(&(size + past).to_string()),
    );
    assert_eq!(b.ini_text().len(), size);
    match Slide::open(b.in_memory()) {
        Ok(s) => {
            assert!(opens);
            check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
        }
        Err(e) => {
            assert!(!opens, "{e}");
            assert_corrupt(&e);
            assert!(e.to_string().contains("non-hierarchical values"), "{e}");
        }
    }
}

/// The bound of the layer values is their sum over the layers. Two
/// layers of a little more than half the file's size each are refused, though each alone is
/// under it; a bound on the largest layer would let 4,096 such layers through.
#[rstest]
#[case::sum_within(0, true)]
#[case::sum_past(2, false)]
#[timeout(Duration::from_secs(60))]
fn layer_values_are_bounded_as_a_sum_over_layers(#[case] extra: usize, #[case] opens: bool) {
    let mut b = build(&Opts::default());
    for i in 0..200 {
        b.set("PADDING", &format!("KEY_{i:03}"), Some(&"x".repeat(90)));
    }
    b.set("HIERARCHICAL", "NONHIER_COUNT", Some("2"));
    for i in 0..2 {
        b.set(
            "HIERARCHICAL",
            &format!("NONHIER_{i}_NAME"),
            Some(&format!("layer {i}")),
        );
        b.set("HIERARCHICAL", &format!("NONHIER_{i}_COUNT"), Some("00000"));
    }
    let size = b.ini_text().len();
    assert!((20_002..65_536).contains(&size), "{size}");
    // two layers of `size / 2` values, plus `extra` split between them: 5 digits each
    let (a, c) = (size / 2 + extra / 2, size - size / 2 + extra - extra / 2);
    assert!(a < size && c < size);
    b.set("HIERARCHICAL", "NONHIER_0_COUNT", Some(&format!("{a:05}")));
    b.set("HIERARCHICAL", "NONHIER_1_COUNT", Some(&format!("{c:05}")));
    assert_eq!(b.ini_text().len(), size);
    match Slide::open(b.in_memory()) {
        Ok(s) => {
            assert!(opens);
            check(&s.read_region(0, 0, 0, 8, 8).unwrap(), 0, 0, l0);
        }
        Err(e) => {
            assert!(!opens, "{e}");
            assert_corrupt(&e);
            assert!(e.to_string().contains("non-hierarchical values"), "{e}");
        }
    }
}

/// Copies of a record place its tiles once. 4,096 level-0 records
/// (64 x 64 camera images) and 4,096 copies of one level-1 record whose concat factor (2^6)
/// covers every image: placing each copy would make 2^24 tiles from a 131 KB `Index.dat`
/// (+956 MiB, 4.8 s); only the last copy is placed now, as one copy is. The slide is refused later
/// (level 1 has no tile size), which is not what is tested.
#[rstest]
#[case::one(1)]
#[case::copies(4096)]
#[timeout(Duration::from_secs(60))]
fn copies_of_a_record_place_its_tiles_once(#[case] copies: usize) {
    let n: usize = 64;
    let mut b = build(&Opts::default());
    let rec0 = b.index[b.at.pages[0] + 8..b.at.pages[0] + 24].to_vec();
    let rec1 = b.index[b.at.pages[1] + 8..b.at.pages[1] + 24].to_vec();
    let mut ix = b"01.02".to_vec();
    ix.extend_from_slice(SLIDE_ID.as_bytes());
    let hier_ptr = ix.len();
    ix.extend_from_slice(&[0; 8]);
    let hier = ix.len();
    ix[hier_ptr..hier_ptr + 4].copy_from_slice(&(hier as i32).to_le_bytes());
    ix.extend_from_slice(&[0; 8]);
    for k in 0..2usize {
        let slot = ix.len();
        ix[hier + 4 * k..hier + 4 * k + 4].copy_from_slice(&(slot as i32).to_le_bytes());
        ix.extend_from_slice(&[0; 8]);
        let page = ix.len();
        ix[slot + 4..slot + 8].copy_from_slice(&(page as i32).to_le_bytes());
        let count = if k == 0 { n * n } else { copies };
        ix.extend_from_slice(&(count as i32).to_le_bytes());
        ix.extend_from_slice(&0i32.to_le_bytes());
        for r in 0..count {
            if k == 0 {
                ix.extend_from_slice(&(r as i32).to_le_bytes());
                ix.extend_from_slice(&rec0[4..16]);
            } else {
                ix.extend_from_slice(&rec1);
            }
        }
    }
    let nonhier = ix.len();
    ix[hier_ptr + 4..hier_ptr + 8].copy_from_slice(&(nonhier as i32).to_le_bytes());
    b.index = ix;
    b.set("GENERAL", "IMAGENUMBER_X", Some(&n.to_string()));
    b.set("GENERAL", "IMAGENUMBER_Y", Some(&n.to_string()));
    // an overlap: the level is cut by the camera positions (one tile per image covered)
    b.set("LAYER_0_LEVEL_0_SECTION", "OVERLAP_X", Some("1"));
    b.set("LAYER_0_LEVEL_1_SECTION", "IMAGE_CONCAT_FACTOR", Some("6"));
    assert!(b.index.len() < 140_000, "{}", b.index.len());
    #[cfg(target_os = "linux")]
    let before = peak_mib();
    let started = std::time::Instant::now();
    let got = Slide::open(b.in_memory());
    let took = started.elapsed();
    #[cfg(target_os = "linux")]
    {
        let grew = peak_mib().saturating_sub(before);
        assert!(grew < 64, "{grew} MiB");
    }
    assert!(took < Duration::from_secs(2), "{took:?}");
    if let Err(e) = got {
        assert_corrupt(&e);
        assert!(!over_the_table_budget(&e), "{e}");
    }
}

/// An `Index.dat` for `b`'s slide of one page a level holding `levels[k]`: the camera image
/// index of each record, all naming the stored image of `b`'s level-1 record.
fn index_of(b: &Built, levels: &[Vec<i32>]) -> Vec<u8> {
    let item = b.index[b.at.pages[1] + 12..b.at.pages[1] + 24].to_vec();
    let mut ix = b"01.02".to_vec();
    ix.extend_from_slice(SLIDE_ID.as_bytes());
    let hier_ptr = ix.len();
    ix.extend_from_slice(&[0; 8]);
    let hier = ix.len();
    ix[hier_ptr..hier_ptr + 4].copy_from_slice(&(hier as i32).to_le_bytes());
    ix.extend_from_slice(&vec![0; 4 * levels.len()]);
    for (k, recs) in levels.iter().enumerate() {
        let slot = ix.len();
        ix[hier + 4 * k..hier + 4 * k + 4].copy_from_slice(&(slot as i32).to_le_bytes());
        ix.extend_from_slice(&[0; 8]);
        let page = ix.len();
        ix[slot + 4..slot + 8].copy_from_slice(&(page as i32).to_le_bytes());
        ix.extend_from_slice(&(recs.len() as i32).to_le_bytes());
        ix.extend_from_slice(&0i32.to_le_bytes());
        for &idx in recs {
            ix.extend_from_slice(&idx.to_le_bytes());
            ix.extend_from_slice(&item);
        }
    }
    let nonhier = ix.len();
    ix[hier_ptr + 4..hier_ptr + 8].copy_from_slice(&(nonhier as i32).to_le_bytes());
    ix
}

/// `b` with a third level, of concat factor 1 (concat 4).
fn with_level_2(b: &mut Built) {
    let l1 = b
        .ini
        .iter()
        .find(|(g, _)| g == "LAYER_0_LEVEL_1_SECTION")
        .unwrap()
        .1
        .clone();
    b.ini.push(("LAYER_0_LEVEL_2_SECTION".into(), l1));
    b.set("HIERARCHICAL", "HIER_0_COUNT", Some("3"));
    b.set("HIERARCHICAL", "HIER_0_VAL_2", Some("ZoomLevel_2"));
    b.set(
        "HIERARCHICAL",
        "HIER_0_VAL_2_SECTION",
        Some("LAYER_0_LEVEL_2_SECTION"),
    );
}

/// Opens `b` from memory with `tile_table_bytes` of `max` (the default when `None`).
fn open_within(b: &Built, max: Option<u64>) -> crate::Result<crate::api::Slide> {
    let mut opts = crate::OpenOptions::default();
    if let Some(max) = max {
        opts = opts.with_limits(crate::Limits {
            tile_table_bytes: ByteSize::bytes(max),
            ..crate::Limits::DEFAULT
        });
    }
    engine().open_with(b.in_memory(), opts)
}

/// Whether `e` is the open's charge passing `tile_table_bytes`.
fn over_the_table_budget(e: &Error) -> bool {
    matches!(
        e,
        Error::LimitExceeded {
            limit: crate::core::error::Limit::TileTableBytes,
            ..
        }
    )
}

/// One record a level whose concat factor covers every camera image
/// (2048 x 2048 images, level-0 factor 11, an overlap: the level is cut by the camera
/// positions) placed 2^22 tiles a level from a 91-byte `Index.dat` (+1,069 MiB, 8.5 s; at
/// 4096 x 4096 the process aborted under a 4 GiB cap). The open charges its positions, steps
/// and tiles to `tile_table_bytes` now: under 80 MiB (68 MiB of positions) it is refused after
/// some 42,000 tiles, quickly and in little more than the positions' memory.
#[rstest]
#[timeout(Duration::from_secs(60))]
fn the_tiles_of_one_record_are_charged_to_the_table_budget() {
    let n = 2048;
    let mut b = build(&Opts::default());
    b.index = index_of(&b, &[vec![0], vec![0]]);
    assert!(b.index.len() < 100, "{}", b.index.len());
    b.set("GENERAL", "IMAGENUMBER_X", Some(&n.to_string()));
    b.set("GENERAL", "IMAGENUMBER_Y", Some(&n.to_string()));
    b.set("LAYER_0_LEVEL_0_SECTION", "OVERLAP_X", Some("1"));
    b.set("LAYER_0_LEVEL_0_SECTION", "IMAGE_CONCAT_FACTOR", Some("11"));
    #[cfg(target_os = "linux")]
    let before = peak_mib();
    let started = std::time::Instant::now();
    let e = open_within(&b, Some(80 << 20)).err().expect("refused");
    let took = started.elapsed();
    #[cfg(target_os = "linux")]
    {
        let grew = peak_mib().saturating_sub(before);
        assert!(grew < 128, "{grew} MiB");
    }
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert!(over_the_table_budget(&e), "{e}");
    assert_eq!(e.kind(), ErrorKind::BadInput);
}

/// The budget is one for all levels. 64 x 64 camera images, one record
/// a level covering them all (level-0 factor 6, an overlap): each level places 4,096 tiles
/// (about 1.3 MB charged), both together 2.6 MB. Under 2 MB the first level opens and the
/// second is refused; a budget of each level alone would pass. At the default the slide is
/// not refused for its tables.
#[rstest]
#[case::tight(Some(2_000_000), true)]
#[case::default(None, false)]
fn the_tiles_of_all_levels_share_the_table_budget(#[case] max: Option<u64>, #[case] refused: bool) {
    let n = 64;
    let mut b = build(&Opts::default());
    b.index = index_of(&b, &[vec![0], vec![0]]);
    b.set("GENERAL", "IMAGENUMBER_X", Some(&n.to_string()));
    b.set("GENERAL", "IMAGENUMBER_Y", Some(&n.to_string()));
    b.set("LAYER_0_LEVEL_0_SECTION", "OVERLAP_X", Some("1"));
    b.set("LAYER_0_LEVEL_0_SECTION", "IMAGE_CONCAT_FACTOR", Some("6"));
    match open_within(&b, max) {
        Err(e) if refused => assert!(over_the_table_budget(&e), "{e}"),
        Err(e) => assert!(!over_the_table_budget(&e), "{e}"),
        Ok(_) => assert!(!refused, "opened"),
    }
}

/// The level's items and their spatial index are charged too. 64 x 64
/// camera images of 3,500 x 3,500 pixels, one record each: 4,096 tiles, each in 49 to 64 of
/// the index's 512-pixel buckets (about 46 MB of index for some 1.2 MB of positions, steps and
/// tiles). Under 16 MB the open is refused; before the index was charged it opened. At the
/// default the slide opens.
#[rstest]
#[case::tight(Some(16 << 20), true)]
#[case::default(None, false)]
#[timeout(Duration::from_secs(60))]
fn the_spatial_index_is_charged_to_the_table_budget(
    #[case] max: Option<u64>,
    #[case] refused: bool,
) {
    let n = 64i32;
    let mut b = build(&Opts::default());
    b.index = index_of(&b, &[(0..n * n).collect(), vec![0]]);
    b.set("GENERAL", "IMAGENUMBER_X", Some(&n.to_string()));
    b.set("GENERAL", "IMAGENUMBER_Y", Some(&n.to_string()));
    b.set("LAYER_0_LEVEL_0_SECTION", "DIGITIZER_WIDTH", Some("3500"));
    b.set("LAYER_0_LEVEL_0_SECTION", "DIGITIZER_HEIGHT", Some("3500"));
    match open_within(&b, max) {
        Err(e) => {
            assert!(refused, "{e}");
            assert!(over_the_table_budget(&e), "{e}");
        }
        Ok(s) => {
            assert!(!refused, "opened");
            assert_eq!(s.levels()[0].width, 64 * 3500);
        }
    }
}

/// The values `tile_table_bytes` is checked against during the open, in order: each budget
/// refuses the open at the first check past it and names that check's value, so a budget of
/// that value goes on to the next.
fn charges_at_open(b: &Built) -> Vec<u64> {
    let mut seen = Vec::new();
    let mut max = 1;
    loop {
        match open_within(b, Some(max)) {
            Err(Error::LimitExceeded {
                limit: crate::core::error::Limit::TileTableBytes,
                value,
                ..
            }) => {
                assert!(value > max && seen.len() < 1000, "{value} after {seen:?}");
                seen.push(value);
                max = value;
            }
            Err(e) => panic!("{e}"),
            Ok(_) => return seen,
        }
    }
}

/// Each level charges two items a tile kept (the list made from the
/// kept tiles and its `Arc<[Placed]>`), then its spatial index, each before it is made. The
/// open's charges, read one check at a time, step by exactly those.
#[test]
fn each_level_charges_its_items_then_its_index() {
    use crate::core::source::{Layout, Placed, SpatialIndex};
    assert_eq!(size_of::<Placed>(), 48);
    let b = build(&Opts::default());
    let charges = charges_at_open(&b);
    let steps: Vec<u64> = charges
        .iter()
        .scan(0, |before, &c| Some(c - std::mem::replace(before, c)))
        .collect();
    let s = open_within(&b, None).unwrap();
    let mut levels = 0;
    for level in &s.state().desc.images[0].levels {
        let Layout::Placed { items, .. } = &level.layout else {
            continue;
        };
        if items.is_empty() {
            continue;
        }
        let want = [items.len() as u64 * 2 * 48, SpatialIndex::bytes_for(items)];
        assert!(
            steps.windows(2).any(|w| w == want),
            "{want:?} not in {steps:?}"
        );
        levels += 1;
    }
    assert!(levels >= 2, "{levels}");
}

/// Steps that place nothing are charged too, all levels together.
/// 128 x 128 camera images without positions; level 0 places image 0 only; levels 1 and 2
/// (concat 2 and 4) hold a record for every image they can, and each record checks every
/// camera image it covers for one level 0 placed: 16,384 steps a level, 16 bytes each, on
/// 278,528 bytes of positions. Under 750,000 bytes level 1 opens (about 606,000 charged) and
/// level 2 is refused (about 885,000); a budget of each level alone, or steps not charged,
/// would pass. At the default the slide opens.
#[rstest]
#[case::tight(Some(750_000), true)]
#[case::default(None, false)]
fn the_steps_of_all_levels_share_the_table_budget(#[case] max: Option<u64>, #[case] refused: bool) {
    let n = 128i32;
    let mut b = build(&Opts::default());
    with_level_2(&mut b);
    let every = |c: i32| -> Vec<i32> {
        (0..n / c)
            .flat_map(|y| (0..n / c).map(move |x| y * c * n + x * c))
            .collect()
    };
    b.index = index_of(&b, &[vec![0], every(2), every(4)]);
    b.set("GENERAL", "IMAGENUMBER_X", Some(&n.to_string()));
    b.set("GENERAL", "IMAGENUMBER_Y", Some(&n.to_string()));
    match open_within(&b, max) {
        Err(e) => {
            assert!(refused, "{e}");
            assert!(over_the_table_budget(&e), "{e}");
        }
        Ok(s) => {
            assert!(!refused, "opened");
            assert_eq!(s.levels().len(), 3);
        }
    }
}

// --- associated images sized on their first read: hostile headers, limits, threads ---

/// `macro_apart` with its macro JPEG replaced by `jpeg`.
fn apart_with(jpeg: Vec<u8>) -> Built {
    let mut b = macro_apart();
    let len = i32::try_from(jpeg.len()).unwrap();
    b.data[2] = jpeg;
    let item = b.at.items[0];
    b.patch(item + 20, len);
    b
}

/// The offset of the SOF marker of `j`.
fn sof_at(j: &[u8]) -> usize {
    (2..j.len() - 1)
        .find(|&i| j[i] == 0xff && (0xc0..=0xc2).contains(&j[i + 1]))
        .unwrap()
}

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

/// The macro JPEG with its SOF declaring `w` x `h`.
fn macro_of(w: u16, h: u16) -> Vec<u8> {
    let mut j = MACRO_JPEG.to_vec();
    let s = sof_at(&j);
    j[s + 5..s + 7].copy_from_slice(&h.to_be_bytes());
    j[s + 7..s + 9].copy_from_slice(&w.to_be_bytes());
    j
}

/// The length of the macro's header, SOI to the end of SOS.
fn macro_header_len() -> usize {
    crate::codecs::jpeg_header(MACRO_JPEG).unwrap().unwrap().len
}

/// The error under any number of [`Error::Shared`].
fn unshared(e: &Error) -> &Error {
    match e {
        Error::Shared(inner) => unshared(inner),
        e => e,
    }
}

/// What a hostile macro gives.
#[derive(Clone, Copy, Debug)]
enum Gives {
    Size(u32, u32),
    Failure,
    /// Whatever was recorded: the JPEG decoder decides.
    AsRecorded,
}

/// A hostile macro header: the same size, pixels and failures
/// as recorded, from files, memory and a store. Headers past the first 64 KiB read
/// (one byte past it, 200 KiB, 5 MiB, and 17 MiB, past a 16 MiB cap) are read in
/// longer rounds and decode; a frame of width or height 0 or 65535 x 65535, a cut scan, a
/// header alone, an empty item or an SOI alone fail every read.
#[rstest]
#[timeout(Duration::from_secs(60))]
#[case::app_64k_and_1(macro_after_app((64 << 10) + 1), Gives::Size(24, 16))]
#[case::app_200k(macro_after_app(200 << 10), Gives::Size(24, 16))]
#[case::app_5m(macro_after_app(5 << 20), Gives::Size(24, 16))]
#[case::app_17m(macro_after_app(17 << 20), Gives::Size(24, 16))]
#[case::height_0(macro_of(24, 0), Gives::Failure)]
#[case::width_0(macro_of(0, 16), Gives::Failure)]
#[case::huge(macro_of(65535, 65535), Gives::Failure)]
#[case::bigger(macro_of(48, 32), Gives::AsRecorded)]
#[case::smaller(macro_of(8, 8), Gives::AsRecorded)]
#[case::scan_cut(MACRO_JPEG[..macro_header_len() + 10].to_vec(), Gives::Failure)]
#[case::header_only(MACRO_JPEG[..macro_header_len()].to_vec(), Gives::Failure)]
#[case::empty(Vec::new(), Gives::Failure)]
#[case::soi_only(vec![0xff, 0xd8], Gives::Failure)]
fn hostile_macro_headers_read_as_recorded(#[case] jpeg: Vec<u8>, #[case] want: Gives) {
    let b = apart_with(jpeg);
    let d = TempDir::new("mrxs-hostile-macro");
    let p = b.write(&d);
    let got = engine()
        .open(&p)
        .unwrap()
        .read_associated("macro")
        .map(|i| (i.width(), i.height()));
    match (want, &got) {
        (Gives::Size(w, h), Ok(wh)) => assert_eq!(*wh, (w, h)),
        (Gives::Failure, Err(_)) | (Gives::AsRecorded, _) => {}
        (want, got) => panic!("{want:?}: {got:?}"),
    }
    same_as_recorded(&p, &d, &b);
}

/// A macro over 2^28 pixels fails on its size, before the chunk is fetched or checked
/// against `decode_pixels` (`exec::whole`'s check on the size its header gives).
#[test]
fn a_huge_macro_fails_on_its_size() {
    let b = apart_with(macro_of(65535, 65535));
    let s = engine().open(b.in_memory()).unwrap();
    for _ in 0..2 {
        let e = s.read_associated("macro").unwrap_err();
        assert!(
            matches!(unshared(&e), Error::Corrupt(_)),
            "not the size check: {e:?}"
        );
        assert!(
            e.to_string().contains("associated image of 65535x65535"),
            "{e}"
        );
    }
}

/// `image_bytes` one under the macro's 24 x 16 x 3 = 1152 bytes, at it and one over: refused
/// under, before its pixels are fetched (from a store: its header only), read at and over.
#[rstest]
#[case::under(1151, false)]
#[case::at(1152, true)]
#[case::over(1153, true)]
fn image_bytes_on_the_first_read(#[case] image_bytes: u64, #[case] reads: bool) {
    let limits = crate::Limits {
        image_bytes: ByteSize::bytes(image_bytes),
        ..crate::Limits::DEFAULT
    };
    let b = macro_apart();
    let d = TempDir::new("mrxs-image-bytes");
    let p = b.write(&d);
    for loc in [Location::from(&p), b.in_memory()] {
        let s = engine()
            .open_with(loc, crate::OpenOptions::default().with_limits(limits))
            .unwrap();
        for _ in 0..2 {
            match s.read_associated("macro") {
                Ok(m) => {
                    assert!(reads, "read under {image_bytes}");
                    assert_eq!((m.width(), m.height()), (24, 16));
                }
                Err(e) => {
                    assert!(!reads, "{e}");
                    assert!(
                        matches!(
                            unshared(&e),
                            Error::LimitExceeded {
                                limit: crate::core::error::Limit::ImageBytes,
                                value: 1152,
                                ..
                            }
                        ),
                        "{e:?}"
                    );
                }
            }
        }
    }
}

/// The macro's bytes against `tile_bytes`, one under its length and at it, a header past the
/// first read (200 KiB): under, each read fails on the limit with no request; at, it reads.
#[cfg(feature = "object-store")]
#[rstest]
#[case::under(-1, false)]
#[case::at(0, true)]
fn tile_bytes_on_the_first_read(#[case] off: i64, #[case] reads: bool) {
    use crate::store::faulty::Faulty;

    let jpeg = macro_after_app(200 << 10);
    let tile_bytes = (jpeg.len() as u64).checked_add_signed(off).unwrap();
    let b = apart_with(jpeg);
    let store = Faulty::new();
    for (n, mut bytes) in b.files() {
        if n == "s.mrxs" {
            bytes = b"[GENERAL]".to_vec();
        }
        store.put(&n, bytes);
    }
    let e = store_engine(Arc::clone(&store), "mrxs-tile-bytes");
    let limits = crate::Limits {
        tile_bytes: ByteSize::bytes(tile_bytes),
        ..crate::Limits::DEFAULT
    };
    let s = e
        .open_with(
            Location::Url("mem://mrxs-tile-bytes/s.mrxs".into()),
            crate::OpenOptions::default().with_limits(limits),
        )
        .unwrap();
    let requests = || store.all_gets() + store.heads();
    for pass in 0..2 {
        let before = requests();
        match s.read_associated("macro") {
            Ok(m) => {
                assert!(reads, "read under {tile_bytes}");
                assert_eq!((m.width(), m.height()), (24, 16));
            }
            Err(e) => {
                assert!(!reads, "{e}");
                assert!(
                    matches!(
                        unshared(&e),
                        Error::LimitExceeded {
                            limit: crate::core::error::Limit::TileBytes,
                            ..
                        }
                    ),
                    "{e:?}"
                );
                assert_eq!(requests(), before, "pass {pass}");
            }
        }
    }
}

/// An engine of two decode threads whose URLs `mem://<bucket>/...` read `store`,
/// hedges off (the tests count requests).
#[cfg(feature = "object-store")]
fn store_engine(store: Arc<crate::store::faulty::Faulty>, bucket: &str) -> Engine {
    let e = Engine::builder()
        .threads(2)
        .store(crate::store::faulty::counted())
        .build()
        .unwrap();
    e.remotes()
        .with_client(&format!("mem://{bucket}"), store)
        .unwrap();
    e
}

/// The requests of a macro's first read on a store, its header within the first 64 KiB read
/// or past it: the rounds of its header (64 KiB, then four times more each) each read only the
/// bytes past the round before, and a header within the data file's first block (the open's,
/// kept) costs the body no request more. A round past that block is a metadata read over
/// 64 KiB: exact and not kept, so the body (a read of tiles, in blocks) fetches those bytes
/// again (`again`). A round of over 4 MiB is spread over parallel requests of 2 MiB: the
/// 17 MiB header's round from 4 to 16 MiB takes 6 of them. The second read costs none.
#[cfg(feature = "object-store")]
#[rstest]
#[case::small(MACRO_JPEG.to_vec(), 1, false)]
#[case::app_200k(macro_after_app(200 << 10), 1, false)]
// the data file's open, the rounds to 4 MiB and to the end, the body past the first block
#[case::app_5m(macro_after_app(5 << 20), 4, true)]
// the open, the rounds to 4 MiB (1), 16 MiB (6) and the end (1), the body in runs of 8 MiB (3)
#[case::app_17m(macro_after_app(17 << 20), 12, true)]
fn requests_of_a_first_read(#[case] jpeg: Vec<u8>, #[case] want: u64, #[case] again: bool) {
    use crate::store::faulty::Faulty;

    let b = apart_with(jpeg);
    let store = Faulty::new();
    for (n, mut bytes) in b.files() {
        if n == "s.mrxs" {
            bytes = b"[GENERAL]".to_vec();
        }
        store.put(&n, bytes);
    }
    let e = store_engine(Arc::clone(&store), "mrxs-first-read");
    let s = e
        .open(Location::Url("mem://mrxs-first-read/s.mrxs".into()))
        .unwrap();
    let requests = || store.all_gets() + store.heads();
    let before = requests();
    let seen = store.ranges().len();
    let m = s.read_associated("macro").unwrap();
    assert_eq!((m.width(), m.height()), (24, 16));
    let first = requests() - before;
    let fetched: u64 = store.ranges()[seen..].iter().map(|r| r.end - r.start).sum();
    let before = requests();
    s.read_associated("macro").unwrap();
    let ranges = store.ranges();
    assert_eq!((first, requests() - before), (want, 0), "{ranges:?}");
    let len = b.data[2].len() as u64;
    // the bytes past the data file's first block, fetched by the header's rounds and the body
    let twice = if again { len - (1 << 20) } else { 0 };
    assert_eq!(fetched, len + twice, "{ranges:?}");
}

/// 8 threads first-read the macro at once, 20 times, each time on a new engine, from files,
/// memory and a store: every one gets the recorded size and
/// pixels. On the store, the 8 first reads cost one request, as one read alone: the store's
/// flights merge them.
#[rstest]
#[timeout(Duration::from_secs(120))]
#[case::file("file")]
#[case::memory("memory")]
#[cfg_attr(feature = "object-store", case::store("store"))]
fn concurrent_first_reads_of_an_associated_image(#[case] how: &str) {
    let b = macro_apart();
    let d = TempDir::new("mrxs-concurrent-assoc");
    let p = b.write(&d);
    golden_summary!("mrxs", &p);
    let want = golden!("mrxs", &p)
        .unwrap()
        .read_associated_image("macro")
        .unwrap();
    let mut counts = Vec::new();
    for round in 0..20 {
        let (s, count): (crate::api::Slide, Box<dyn Fn() -> u64>) = match how {
            "file" => (engine().open(&p).unwrap(), Box::new(|| 0)),
            "memory" => (engine().open(b.in_memory()).unwrap(), Box::new(|| 0)),
            #[cfg(feature = "object-store")]
            _ => {
                let store = crate::store::faulty::Faulty::new();
                for (n, mut bytes) in b.files() {
                    if n == "s.mrxs" {
                        bytes = b"[GENERAL]".to_vec();
                    }
                    store.put(&n, bytes);
                }
                let e = store_engine(Arc::clone(&store), "mrxs-concurrent");
                let s = e
                    .open(Location::Url("mem://mrxs-concurrent/s.mrxs".into()))
                    .unwrap();
                (s, Box::new(move || store.all_gets() + store.heads()))
            }
            #[cfg(not(feature = "object-store"))]
            _ => unreachable!(),
        };
        let before = count();
        let bar = Arc::new(std::sync::Barrier::new(8));
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let (s, bar) = (s.clone(), Arc::clone(&bar));
                std::thread::spawn(move || {
                    bar.wait();
                    s.read_associated("macro")
                })
            })
            .collect();
        for h in hs {
            let a = h.join().unwrap().unwrap();
            assert_eq!(
                (a.width(), a.height()),
                (want.width, want.height),
                "{round}"
            );
            assert!(a.as_bytes() == want.data, "{round}");
        }
        counts.push(count() - before);
    }
    eprintln!("{how}: requests of 8 concurrent first reads, per round: {counts:?}");
    if how == "store" {
        assert!(counts.iter().all(|&n| n == 1), "{counts:?}");
    }
}

/// A macro whose JPEG frame declares a side of 0 (a DNL height, or damaged), sized on its
/// read: listed with size 0, a JPEG decode error on each read, as recorded (the shared
/// associated-JPEG sizing).
#[test]
fn a_macro_frame_of_size_0_is_damaged() {
    use crate::formats::associated::frame_0::{SIDES, check, with_frame};
    for (w, h) in SIDES {
        let b = apart_with(with_frame(MACRO_JPEG, w, h));
        let d = TempDir::new("mrxs-macro-size-0");
        let p = b.write(&d);
        golden_summary!("mrxs", &p);
        let gold = golden!("mrxs", &p).unwrap();
        for loc in [Location::from(&p), b.in_memory()] {
            let s = engine().open(loc).unwrap();
            check(&s, &gold, "macro", &format!("{w}x{h}"));
        }
    }
}

/// The MRXS fuzz seed: the slide of [`build`], in the fuzz target's layout.
#[cfg(feature = "fuzzing")]
#[test]
#[ignore = "writes the fuzz seeds: LAMELLE_FUZZ_SEEDS=<dir>"]
fn write_fuzz_seed() {
    let files = build(&Opts::default()).files();
    let input = crate::fuzzing::bundle_input("mrxs", &files);
    crate::fuzzing::write_fuzz_seed("mrxs", "two-levels", &input);
}
