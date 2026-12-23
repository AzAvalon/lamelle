//! The VSI driver: edge cases (through [`Slide`], a thin adapter with per-call methods), and
//! slides read against the golden tables, from files and from a store.
//!
//! The slides are written here: a `.vsi` (a tag tree, or a TIFF holding the macro and the
//! label) and `_s_/stack*/frame_t.ets` files of uncompressed tiles, every pixel known. The
//! edges: the true image size from the tag tree cropping the tile grid, tiles missing or
//! recorded twice, levels without tiles, tile records out of the file, several stacks where
//! one bad or unreadable ETS file must not take the slide down, short tiles failing alone.

use std::path::{Path, PathBuf};

use lamelle_testkit::slides::{Dir, TempDir, pixel, tiff_dirs};
use rstest::rstest;

use crate::{ByteSize, Error, api::Engine, core::geom::Region};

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
    fn open(p: &Path) -> crate::Result<Slide> {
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

    fn data_regions(&self, level: usize) -> crate::Result<Vec<Region>> {
        self.0.data_regions(level)
    }

    fn flavor(&self) -> &str {
        self.0.info().flavor
    }
}

/// An engine of two decode threads.
fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

// --- edge cases ---

/// Background of the ETS header.
const BG: [u8; 3] = [250, 240, 230];
const T: u32 = 4;

/// Pixel (x, y) of level `level`.
fn vpx(level: u32, x: u32, y: u32) -> [u8; 3] {
    [
        (level * 80 + 7) as u8,
        (x * 9 + 1) as u8,
        (y * 11 + 2) as u8,
    ]
}

/// A tile record: level, column, row, and its bytes (`None`: the raw tile of [`vpx`]).
#[derive(Clone)]
struct Tile {
    level: u32,
    col: u32,
    row: u32,
    data: Option<Vec<u8>>,
}

fn tile(level: u32, col: u32, row: u32) -> Tile {
    Tile {
        level,
        col,
        row,
        data: None,
    }
}

fn raw(t: &Tile) -> Vec<u8> {
    (0..T)
        .flat_map(|y| (0..T).flat_map(move |x| vpx(t.level, t.col * T + x, t.row * T + y)))
        .collect()
}

/// ETS header values.
#[derive(Clone)]
struct Ets {
    pixel_type: u32,
    channels: u32,
    codec: u32,
    /// Tile width and height.
    side: u32,
    tiles: Vec<Tile>,
    /// Applied to the tile table (offset of the first record, record size) after it is written.
    patch: Option<fn(&mut Vec<u8>, usize, usize)>,
}

impl Default for Ets {
    /// 3 x 2 tiles of level 0, 2 x 1 of level 1.
    fn default() -> Ets {
        let mut tiles = Vec::new();
        for r in 0..2 {
            for c in 0..3 {
                tiles.push(tile(0, c, r));
            }
        }
        tiles.extend([tile(1, 0, 0), tile(1, 1, 0)]);
        Ets {
            pixel_type: 2,
            channels: 3,
            codec: 0,
            side: T,
            tiles,
            patch: None,
        }
    }
}

impl Ets {
    fn bytes(&self) -> Vec<u8> {
        let mut f = vec![0u8; 64];
        f[..4].copy_from_slice(b"SIS\0");
        f[4..8].copy_from_slice(&64u32.to_le_bytes());
        f[12..16].copy_from_slice(&4u32.to_le_bytes());
        f[16..24].copy_from_slice(&64u64.to_le_bytes());
        f[24..28].copy_from_slice(&228u32.to_le_bytes());
        let mut e = vec![0u8; 228];
        e[..4].copy_from_slice(b"ETS\0");
        for (o, v) in [
            (8, self.pixel_type),
            (12, self.channels),
            (20, self.codec),
            (28, self.side),
            (32, self.side),
        ] {
            e[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        e[108..111].copy_from_slice(&BG);
        f.extend_from_slice(&e);
        let mut at = Vec::new();
        for t in &self.tiles {
            let d = t.data.clone().unwrap_or_else(|| raw(t));
            at.push((f.len() as u64, d.len() as u32));
            f.extend_from_slice(&d);
        }
        let table = f.len();
        for (t, (off, len)) in self.tiles.iter().zip(at) {
            for v in [4u32, t.col, t.row, 0, t.level] {
                f.extend_from_slice(&v.to_le_bytes());
            }
            f.extend_from_slice(&off.to_le_bytes());
            f.extend_from_slice(&len.to_le_bytes());
            f.extend_from_slice(&0u32.to_le_bytes());
        }
        f[32..40].copy_from_slice(&(table as u64).to_le_bytes());
        f[40..44].copy_from_slice(&(self.tiles.len() as u32).to_le_bytes());
        if let Some(p) = self.patch {
            p(&mut f, table, 36);
        }
        f
    }
}

/// A `.vsi` holding only a tag tree: one image of `w` x `h` pixels of 0.5 x 0.25 µm, device
/// "VS 1" (UTF-16).
fn vsi_tree(w: i32, h: i32) -> Vec<u8> {
    fn field(out: &mut Vec<u8>, kind: u32, tag: i32, payload: &[u8], last: bool) {
        let next = if last {
            0
        } else {
            (out.len() + 16 + payload.len() - 8) as u32
        };
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&next.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
    }
    let mut d = b"II*\0\0\0\0\0".to_vec();
    d.extend_from_slice(&[24, 0, 0, 0, 0, 0, 0, 0]);
    d.extend_from_slice(&24i64.to_le_bytes());
    d.extend_from_slice(&5u32.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    let rect: Vec<u8> = [0, 0, w, h].iter().flat_map(|v| v.to_le_bytes()).collect();
    let mpp: Vec<u8> = [0.5f64, 0.25]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    let name: Vec<u8> = "VS 1"
        .encode_utf16()
        .flat_map(|c| c.to_le_bytes())
        .collect();
    field(&mut d, 0, 2002, &[], false);
    field(&mut d, 0, 2018, &[], false);
    field(&mut d, 3, 2053, &rect, false);
    field(&mut d, 4, 2019, &mpp, false);
    field(&mut d, 8192, 34, &name, true);
    d.extend_from_slice(&[0; 32]);
    d
}

/// Writes `dir/s.vsi` and each (stack directory, ETS bytes) as `_s_/<stack>/frame_t.ets`.
fn write(name: &str, vsi: &[u8], stacks: &[(&str, Vec<u8>)]) -> (PathBuf, TempDir) {
    let dir = TempDir::new(&format!("vsi-{name}"));
    for (stack, b) in stacks {
        let d = dir.0.join("_s_").join(stack);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("frame_t.ets"), b).unwrap();
    }
    let p = dir.0.join("s.vsi");
    std::fs::write(&p, vsi).unwrap();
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

/// Level `level` of `w` x `h`: [`vpx`] inside, background outside.
fn lv(level: u32, w: i64, h: i64) -> impl Fn(i64, i64) -> [u8; 3] {
    move |x, y| {
        if (0..w).contains(&x) && (0..h).contains(&y) {
            vpx(level, x as u32, y as u32)
        } else {
            BG
        }
    }
}

fn open_err(p: &Path) -> Error {
    match Slide::open(p) {
        Ok(_) => panic!("{} opened", p.display()),
        Err(e) => e,
    }
}

/// Without a tag tree the levels are the tile grids (12 x 8, then halved: 6 x 4).
#[test]
fn grids_without_a_tag_tree() {
    let (p, _d) = write("grid", b"II*\0", &[("stack10001", Ets::default().bytes())]);
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.flavor(), "olympus");
    let l: Vec<_> = s
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width))
        .collect();
    assert_eq!(l, [(12, 8, 1.0, T), (6, 4, 2.0, T)]);
    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "olympus-vsi");
    assert_eq!(props["olympus.scanner"], "Olympus VS");
    assert_eq!(props["openslide.background-color"], "FAF0E6");
    assert!(!props.contains_key("openslide.mpp-x"));
    check(&s.read_region(0, 0, 0, 12, 8).unwrap(), 0, 0, lv(0, 12, 8));
    check(
        &s.read_region(1, -1, -1, 9, 6).unwrap(),
        -1,
        -1,
        lv(1, 6, 4),
    );
    assert_eq!(s.data_regions(0).unwrap().len(), 1);
    assert!(s.associated_images().is_empty());
}

/// The tag tree's image of 10 x 7 (3 x 2 tiles of 4) sizes level 0; the tiles' pixels past it
/// are not shown, whatever the region.
#[rstest]
#[case::whole(0, 0, 10, 7)]
#[case::last_pixel(9, 6, 1, 1)]
#[case::one_past(10, 7, 1, 1)]
#[case::straddling_the_far_corner(8, 5, 4, 4)]
#[case::straddling_the_origin(-3, -3, 5, 5)]
#[case::far_away(i64::MAX - 5, i64::MAX - 5, 3, 3)]
fn the_tag_tree_size_crops_the_grid(
    #[case] x: i64,
    #[case] y: i64,
    #[case] w: u32,
    #[case] h: u32,
) {
    let (p, _d) = write(
        "tree",
        &vsi_tree(10, 7),
        &[("stack1", Ets::default().bytes())],
    );
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.dimensions(), (10, 7));
    assert_eq!((s.levels()[1].width, s.levels()[1].height), (5, 4));
    let props = s.properties();
    assert_eq!(props["openslide.mpp-x"], "0.5");
    assert_eq!(props["openslide.mpp-y"], "0.25");
    assert_eq!(props["olympus.scanner"], "VS 1");
    check(&s.read_region(0, x, y, w, h).unwrap(), x, y, lv(0, 10, 7));
}

/// A tag tree image whose grid does not match the ETS file's: not used, the grid sizes the
/// level.
#[test]
fn a_tag_tree_of_another_grid_is_not_used() {
    let (p, _d) = write(
        "othertree",
        &vsi_tree(100, 7),
        &[("stack1", Ets::default().bytes())],
    );
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.dimensions(), (12, 8));
    assert!(!s.properties().contains_key("openslide.mpp-x"));
}

/// A column of tiles missing (background; the data regions are the two groups around it), a
/// cell recorded twice (the later record wins), records of another plane (dropped).
#[test]
fn missing_repeated_and_other_plane_tiles() {
    let mut e = Ets::default();
    // column 1 of level 0 removed; (0, 0) recorded again with level 1's pixels
    e.tiles.retain(|t| !(t.level == 0 && t.col == 1));
    let twin = Tile {
        data: Some(raw(&tile(1, 0, 0))),
        ..tile(0, 0, 0)
    };
    e.tiles.push(twin);
    // a tile of plane 1 at (2, 0): its record's third slot set below
    e.tiles.push(Tile {
        data: Some(vec![9; (T * T * 3) as usize]),
        ..tile(0, 2, 0)
    });
    e.patch = Some(|f, table, rs| {
        let n = u32::from_le_bytes(f[40..44].try_into().unwrap()) as usize;
        let last = table + (n - 1) * rs;
        f[last + 12..last + 16].copy_from_slice(&1u32.to_le_bytes());
    });
    let (p, _d) = write("missing", b"II*\0", &[("stack10001", e.bytes())]);
    let s = Slide::open(&p).unwrap();
    let img = s.read_region(0, 0, 0, 12, 8).unwrap();
    check(&img, 0, 0, |x, y| match (x / 4, y / 4) {
        (1, _) => BG,
        (0, 0) => vpx(1, x as u32, y as u32),
        _ => vpx(0, x as u32, y as u32),
    });
    let mut r = s.data_regions(0).unwrap();
    r.sort_by_key(|r| r.x);
    let region = |x| Region {
        x,
        y: 0,
        width: 4,
        height: 8,
    };
    assert_eq!(r, [region(0), region(8)]);
}

/// Level 0 and level 2 recorded, level 1 not: a level without tiles reads as background, and
/// the level after it reads its own tile.
#[test]
fn a_level_without_tiles_between_two_with() {
    let mut e = Ets::default();
    e.tiles.retain(|t| t.level == 0);
    e.tiles.push(tile(2, 0, 0));
    let (p, _d) = write("gap", b"II*\0", &[("stack10001", e.bytes())]);
    let s = Slide::open(&p).unwrap();
    let dims: Vec<_> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(dims, [(12, 8), (6, 4), (3, 2)]);
    check(&s.read_region(1, 0, 0, 6, 4).unwrap(), 0, 0, |_, _| BG);
    check(&s.read_region(2, 0, 0, 3, 2).unwrap(), 0, 0, lv(2, 3, 2));
}

/// The macro and the label: directories 1 and 2 of the `.vsi` TIFF, read whole.
#[test]
fn macro_and_label_from_the_vsi_tiff() {
    let vsi = tiff_dirs(&[
        Dir::rgb(32, 32, 16, 1),
        Dir::rgb(16, 16, 16, 2),
        Dir::rgb(8, 8, 8, 4),
    ]);
    let (p, _d) = write("assoc", &vsi, &[("stack10001", Ets::default().bytes())]);
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.associated_images(), ["macro", "label"]);
    for (name, side, scale) in [("macro", 16u32, 2i64), ("label", 8, 4)] {
        let img = s.read_associated_image(name).unwrap();
        assert_eq!((img.width, img.height), (side, side), "{name}");
        check(&img, 0, 0, |x, y| pixel(x * scale, y * scale));
    }
    assert!(matches!(
        s.read_associated_image("thumbnail"),
        Err(Error::NoAssociatedImage(_))
    ));
}

/// The stack read: the largest ETS file of a stack numbered 10000 or more, else the largest.
#[rstest]
#[case::numbered_wins_over_larger(&["stack1", "stack10001"], 1, (12, 8))]
#[case::largest_numbered(&["stack10002", "stack10001"], 0, (16, 8))]
#[case::largest_of_unnumbered(&["stack1", "stack2"], 0, (16, 8))]
fn the_stack_read(#[case] names: &[&str], #[case] small: usize, #[case] want: (u64, u64)) {
    let mut big = Ets::default();
    big.tiles.extend([tile(0, 3, 0), tile(0, 3, 1)]);
    let stacks: Vec<(&str, Vec<u8>)> = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let e = if i == small {
                Ets::default()
            } else {
                big.clone()
            };
            (*n, e.bytes())
        })
        .collect();
    let (p, _d) = write("pick", b"II*\0", &stacks);
    assert_eq!(Slide::open(&p).unwrap().dimensions(), want);
}

/// ETS bytes whose ETS header has another signature.
fn damaged_ets() -> Vec<u8> {
    let mut b = Ets::default().bytes();
    b[64..68].copy_from_slice(b"XXXX");
    b
}

/// ETS bytes that declare codec 1, which the reader does not have.
fn ets_of_codec_1() -> Vec<u8> {
    Ets {
        codec: 1,
        ..Ets::default()
    }
    .bytes()
}

/// An overview stack that is damaged, or of a codec the reader does not have, is skipped: the
/// slide is read from its own stack.
#[rstest]
#[case::damaged(damaged_ets())]
#[case::unknown_codec(ets_of_codec_1())]
fn an_overview_stack_that_does_not_read_is_skipped(#[case] overview: Vec<u8>) {
    let (p, _d) = write(
        "damaged",
        b"II*\0",
        &[("stack1", overview), ("stack10001", Ets::default().bytes())],
    );
    let s = Slide::open(&p).unwrap();
    check(&s.read_region(0, 0, 0, 12, 8).unwrap(), 0, 0, lv(0, 12, 8));
}

/// The slide's own stack that is damaged, or of a codec the reader does not have, fails the
/// open: the overview beside it does not open as the slide.
#[rstest]
#[case::damaged(damaged_ets(), "corrupt file: ETS: no ETS header")]
#[case::unknown_codec(ets_of_codec_1(), "VSI: unsupported ETS codec 1")]
fn a_slide_stack_that_does_not_read_fails_the_open(#[case] main: Vec<u8>, #[case] what: &str) {
    let (p, _d) = write(
        "damaged-main",
        b"II*\0",
        &[("stack1", Ets::default().bytes()), ("stack10001", main)],
    );
    assert_eq!(open_err(&p).to_string(), what);
}

/// An ETS file that cannot be opened (no read permission) in a stack the slide is not read
/// from: skipped like a damaged one; the slide opens from its stack. The stack the slide is read
/// from (the largest numbered 10000 or more, else the largest, by the listing's sizes)
/// unreadable: the open fails with the permission error, no other stack stands in.
/// `stacks`: (name, large: 16 x 8 instead of 12 x 8). Mode 000 does not stop root (or
/// CAP_DAC_OVERRIDE): when the file still opens, the test is skipped.
#[cfg(unix)]
#[rstest]
#[case::an_overview(&[("stack1", false), ("stack10001", false)], "stack1", Some((12, 8)))]
#[case::the_slide_stack(&[("stack1", false), ("stack10001", false)], "stack10001", None)]
#[case::a_smaller_numbered(&[("stack10001", true), ("stack10002", false)], "stack10002", Some((16, 8)))]
#[case::the_larger_numbered(&[("stack10001", true), ("stack10002", false)], "stack10001", None)]
#[case::the_largest_unnumbered(&[("stack1", true), ("stack2", false)], "stack1", None)]
fn an_unreadable_stack_is_skipped(
    #[case] stacks: &[(&str, bool)],
    #[case] locked: &str,
    #[case] opens: Option<(u64, u64)>,
) {
    use std::os::unix::fs::PermissionsExt;
    let mut big = Ets::default();
    big.tiles.extend([tile(0, 3, 0), tile(0, 3, 1)]);
    let files: Vec<(&str, Vec<u8>)> = stacks
        .iter()
        .map(|&(n, large)| {
            (
                n,
                if large {
                    big.bytes()
                } else {
                    Ets::default().bytes()
                },
            )
        })
        .collect();
    let (p, d) = write("unreadable", b"II*\0", &files);
    let locked = d.0.join("_s_").join(locked).join("frame_t.ets");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let denied = std::fs::File::open(&locked).map(|_| ());
    if denied.is_ok() {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        println!("skipped: running as root, mode 000 does not hide the file");
        return;
    }
    let r = Slide::open(&p);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        denied.map_err(|e| e.kind()),
        Err(std::io::ErrorKind::PermissionDenied),
        "mode 000 must make {} unreadable",
        locked.display()
    );
    match (r, opens) {
        (Ok(s), Some((w, h))) => {
            assert_eq!(s.dimensions(), (w, h));
            check(
                &s.read_region(0, 0, 0, w as u32, h as u32).unwrap(),
                0,
                0,
                lv(0, w as i64, h as i64),
            );
        }
        (Err(Error::Io(e)), None) => {
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        }
        (Ok(s), None) => panic!("opened ({:?}) without the slide's stack", s.dimensions()),
        (Err(e), _) => panic!("{e}"),
    }
}

/// No ETS file where the reader looks for them: refused as corrupt, naming the data directory
/// (by its name in the slide's directory).
#[rstest]
#[case::no_data_dir(&[])]
#[case::not_a_stack(&[("other", "frame_t.ets")])]
#[case::not_an_ets(&[("stack1", "frame_t.txt")])]
#[case::too_deep(&[("stack1/sub", "frame_t.ets")])]
fn no_stack_is_refused(#[case] files: &[(&str, &str)]) {
    let dir = TempDir::new("vsi-nostack");
    for (d, f) in files {
        let d = dir.0.join("_s_").join(d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(f), Ets::default().bytes()).unwrap();
    }
    let p = dir.0.join("s.vsi");
    std::fs::write(&p, b"II*\0").unwrap();
    let e = open_err(&p);
    assert_eq!(
        e.to_string(),
        "corrupt file: VSI: no stack*/frame_*.ets in _s_ or s"
    );
}

/// The data directory is `_s_`, or `s` when `_s_` holds no stack: the pixels come from the one
/// chosen, from files and from a directory without real folders, as a store lists it.
#[rstest]
#[case::the_stem(&["s/stack10001/frame_t.ets"], 12)]
#[case::both(&["_s_/stack10001/frame_t.ets", "s/stack10001/frame_t.ets"], 16)]
#[case::no_stack_in_the_first(&["_s_/notes.txt", "s/stack10001/frame_t.ets"], 12)]
fn the_data_directory(#[case] files: &[&str], #[case] width: u64) {
    // the stack in `_s_` is a tile column wider
    let mut wider = Ets::default();
    wider.tiles.extend([tile(0, 3, 0), tile(0, 3, 1)]);
    let dir = TempDir::new("vsi-datadir");
    let mut mem = crate::core::io::MemDir::new();
    let slide = [("s.vsi", b"II*\0".to_vec())];
    let ets = files.iter().map(|f| {
        let e = if f.starts_with("_s_") {
            wider.bytes()
        } else {
            Ets::default().bytes()
        };
        (*f, e)
    });
    for (f, bytes) in slide.into_iter().chain(ets) {
        let p = dir.0.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &bytes).unwrap();
        mem = mem.with(f, bytes).unwrap();
    }
    let loc = crate::Location::Dir(std::sync::Arc::new(mem), "s.vsi".into());
    for s in [
        Slide::open(&dir.0.join("s.vsi")).unwrap(),
        Slide(engine().open(loc).unwrap()),
    ] {
        assert_eq!(s.dimensions(), (width, 8));
        check(
            &s.read_region(0, 0, 0, width as u32, 8).unwrap(),
            0,
            0,
            lv(0, width as i64, 8),
        );
    }
}

/// A plain file named like the slide without its extension is no data directory, and a slide
/// whose stem names no directory of its own has one candidate only.
#[test]
fn a_file_named_as_the_stem_is_no_data_directory() {
    let dir = TempDir::new("vsi-stemfile");
    std::fs::write(dir.0.join("s"), b"x").unwrap();
    for (slide, tried) in [("s.vsi", "_s_ or s"), (".vsi", "__"), ("...vsi", "_.._")] {
        let p = dir.0.join(slide);
        std::fs::write(&p, b"II*\0").unwrap();
        assert_eq!(
            open_err(&p).to_string(),
            format!("corrupt file: VSI: no stack*/frame_*.ets in {tried}")
        );
    }
}

/// Each awaited step of the open fails in turn, on a slide with both directories: a listing
/// that fails is an error, it does not send the open to the other directory.
#[test]
fn a_failed_listing_does_not_change_the_data_directory() {
    use crate::formats::restart_damage::open_each_step_failing;
    let mut wider = Ets::default();
    wider.tiles.extend([tile(0, 3, 0), tile(0, 3, 1)]);
    let files = [
        ("s.vsi", b"II*\0".to_vec()),
        ("_s_/stack10001/frame_t.ets", wider.bytes()),
        ("s/stack10001/frame_t.ets", Ets::default().bytes()),
    ];
    let opens = open_each_step_failing(&files, "s.vsi");
    assert!(opens.iter().any(Result::is_err));
    for s in opens.into_iter().flatten() {
        assert_eq!(Slide(s).dimensions(), (16, 8));
    }
}

/// Tile records that cannot be right make their ETS file unreadable: the only stack, so the
/// slide is refused cleanly.
#[rstest]
#[case::offset_in_the_header(|f: &mut Vec<u8>, t: usize, _| f[t + 20..t + 28].copy_from_slice(&100u64.to_le_bytes()))]
#[case::offset_zero(|f: &mut Vec<u8>, t: usize, _| f[t + 20..t + 28].copy_from_slice(&0u64.to_le_bytes()))]
#[case::past_the_end(|f: &mut Vec<u8>, t: usize, _| f[t + 28..t + 32].copy_from_slice(&u32::MAX.to_le_bytes()))]
#[case::offset_wraps(|f: &mut Vec<u8>, t: usize, _| f[t + 20..t + 28].copy_from_slice(&(u64::MAX - 2).to_le_bytes()))]
#[case::level_32(|f: &mut Vec<u8>, t: usize, _| f[t + 16..t + 20].copy_from_slice(&32u32.to_le_bytes()))]
#[case::column_huge(|f: &mut Vec<u8>, t: usize, _| f[t + 4..t + 8].copy_from_slice(&(1u32 << 24).to_le_bytes()))]
#[case::other_dimension_count(|f: &mut Vec<u8>, t: usize, _| f[t..t + 4].copy_from_slice(&5u32.to_le_bytes()))]
#[case::table_past_the_end(|f: &mut Vec<u8>, _, _| f[40..44].copy_from_slice(&1000u32.to_le_bytes()))]
#[case::records_bomb(|f: &mut Vec<u8>, _, _| f[40..44].copy_from_slice(&u32::MAX.to_le_bytes()))]
#[case::zero_tile_size(|f: &mut Vec<u8>, _, _| f[64 + 28..64 + 32].copy_from_slice(&0u32.to_le_bytes()))]
#[case::no_sis(|f: &mut Vec<u8>, _, _| f[0] = b'X')]
#[case::three_dimensions(|f: &mut Vec<u8>, _, _| f[12..16].copy_from_slice(&3u32.to_le_bytes()))]
#[case::ets_header_past_the_end(|f: &mut Vec<u8>, _, _| f[16..24].copy_from_slice(&u64::MAX.to_le_bytes()))]
fn bad_tile_tables_are_refused(#[case] patch: fn(&mut Vec<u8>, usize, usize)) {
    let e = Ets {
        patch: Some(patch),
        ..Ets::default()
    };
    let (p, _d) = write("badtable", b"II*\0", &[("stack10001", e.bytes())]);
    let e = open_err(&p);
    assert!(matches!(e, Error::Corrupt { .. }), "{e}");
    assert!(e.to_string().starts_with("corrupt file: ETS: "), "{e}");
}

/// A grid recorded as one tile and its far corner: memory follows the two tiles, and the rest of
/// the level is background.
#[test]
fn a_sparse_grid_holds_its_tiles_alone() {
    let far = (1 << 22) - 1;
    let e = Ets {
        tiles: vec![tile(0, 0, 0), tile(0, far, far)],
        ..Ets::default()
    };
    let (p, _d) = write("sparse", b"II*\0", &[("stack10001", e.bytes())]);
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.0.data_regions(0).unwrap().len(), 2);
}

/// Samples other than 8-bit RGB are unsupported.
#[rstest]
#[case::sixteen_bit(4, 3)]
#[case::grey(2, 1)]
fn other_samples_are_unsupported(#[case] pixel_type: u32, #[case] channels: u32) {
    let e = Ets {
        pixel_type,
        channels,
        ..Ets::default()
    };
    let (p, _d) = write("samples", b"II*\0", &[("stack10001", e.bytes())]);
    let e = open_err(&p);
    assert!(matches!(e, Error::Unsupported { .. }), "{e}");
}

/// A raw tile shorter than its pixels, and one starting like a JPEG that is not: those tiles
/// fail, cleanly and every time, from several threads; the others read before and after.
#[rstest]
#[case::short(vec![1, 2, 3], "corrupt file: VSI: short raw tile")]
// decode errors: the codec named (its message depends on the codec build)
#[case::fake_jpeg(vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0], "Jpeg")]
#[case::fake_j2k(vec![0xff, 0x4f, 0xff, 0x51, 0, 0, 0, 0], "J2k")]
fn a_bad_tile_fails_alone(#[case] data: Vec<u8>, #[case] what: &str) {
    let mut e = Ets::default();
    // the second tile of level 0: (1, 0); the first one keeps the codec sniffing quiet
    e.tiles[1].data = Some(data);
    let (p, _d) = write("badtile", b"II*\0", &[("stack10001", e.bytes())]);
    let s = Slide::open(&p).unwrap();
    let good = |s: &Slide| {
        for (x, y) in [(0, 0), (8, 0), (0, 4), (4, 4), (8, 4)] {
            check(&s.read_region(0, x, y, 4, 4).unwrap(), x, y, lv(0, 12, 8));
        }
    };
    // a failure another read shares comes back as `Shared`
    fn inner(e: &Error) -> &Error {
        match e {
            Error::Shared(e) => inner(e),
            e => e,
        }
    }
    let bad = |s: &Slide| match inner(&s.read_region(0, 4, 0, 4, 4).unwrap_err()) {
        Error::Decode { codec, .. } => assert_eq!(format!("{codec:?}"), what),
        e => assert_eq!(e.to_string(), what),
    };
    good(&s);
    bad(&s);
    std::thread::scope(|sc| {
        for k in 0..8 {
            let s = &s;
            sc.spawn(move || {
                if k % 2 == 0 {
                    bad(s);
                } else {
                    good(s);
                }
            });
        }
    });
    assert!(s.read_region(0, 0, 0, 12, 8).is_err());
    good(&s);
}

/// Tiles of length 0 read as missing (background), not as errors.
#[test]
fn empty_tiles_read_as_missing() {
    let mut e = Ets::default();
    e.tiles[4].data = Some(Vec::new());
    let (p, _d) = write("empty", b"II*\0", &[("stack10001", e.bytes())]);
    let s = Slide::open(&p).unwrap();
    check(&s.read_region(0, 0, 0, 12, 8).unwrap(), 0, 0, |x, y| {
        if (4..8).contains(&x) && y >= 4 {
            BG
        } else {
            vpx(0, x as u32, y as u32)
        }
    });
}

/// A tile longer than `tile_bytes` reads as missing, even when a shorter one came before it.
#[test]
fn a_tile_past_the_limit_reads_as_missing() {
    let mut e = Ets::default();
    let mut long = tile(0, 1, 1);
    long.data = Some(vec![7; 4 * 4 * 3 + 1]);
    e.tiles.push(long);
    let (p, _d) = write("long", b"II*\0", &[("stack10001", e.bytes())]);
    let limits = crate::Limits {
        tile_bytes: ByteSize::bytes(4 * 4 * 3),
        ..Default::default()
    };
    let opts = crate::OpenOptions::default().with_limits(limits);
    let s = Slide(engine().open_with(p.as_path(), opts).unwrap());
    check(&s.read_region(0, 0, 0, 12, 8).unwrap(), 0, 0, |x, y| {
        if (4..8).contains(&x) && y >= 4 {
            BG
        } else {
            vpx(0, x as u32, y as u32)
        }
    });
}

// --- against the golden tables ---

/// The coded tiles of the test kit (`data/codec/`): records of a 4-byte little-endian length
/// and that many bytes, 64 pixels a side.
fn codec_tiles(bytes: &'static [u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while rest.len() >= 4 {
        let (len, tail) = rest.split_at(4);
        let len = u32::from_le_bytes(len.try_into().unwrap()) as usize;
        let (r, tail) = tail.split_at(len);
        out.push(r.to_vec());
        rest = tail;
    }
    out
}

/// An ETS of 64-pixel tiles of `codec` (2 JPEG, 3 JPEG 2000): 3 x 2 tiles of level 0 and one
/// of level 1, from `tiles` in turn; tile (1, 1) of level 0 missing.
fn coded(codec: u32, tiles: &[Vec<u8>]) -> Ets {
    let mut all = Vec::new();
    let mut k = 0;
    for (level, cols, rows) in [(0, 3, 2), (1, 1, 1)] {
        for row in 0..rows {
            for col in 0..cols {
                if (level, col, row) == (0, 1, 1) {
                    continue;
                }
                all.push(Tile {
                    data: Some(tiles[k % tiles.len()].clone()),
                    ..tile(level, col, row)
                });
                k += 1;
            }
        }
    }
    Ets {
        codec,
        side: 64,
        tiles: all,
        ..Ets::default()
    }
}

/// The stacks of a test slide: (stack directory, ETS bytes).
type Stacks = Vec<(&'static str, Vec<u8>)>;

/// The slides of the differential tests: (name, `.vsi` bytes, stacks).
fn golden_cases() -> Vec<(&'static str, Vec<u8>, Stacks)> {
    let jpeg = codec_tiles(include_bytes!(
        "../../../../lamelle-testkit/data/codec/jpeg420.bin"
    ));
    let j2k = codec_tiles(include_bytes!(
        "../../../../lamelle-testkit/data/codec/j2k-rgb.bin"
    ));
    let assoc = tiff_dirs(&[
        Dir::rgb(32, 32, 16, 1),
        Dir::rgb(16, 16, 16, 2),
        Dir::rgb(8, 8, 8, 4),
    ]);
    vec![
        (
            "raw",
            b"II*\0".to_vec(),
            vec![("stack10001", Ets::default().bytes())],
        ),
        ("jpeg", assoc, vec![("stack10001", coded(2, &jpeg).bytes())]),
        (
            "j2k",
            vsi_tree(150, 100),
            vec![
                ("stack1", Ets::default().bytes()),
                ("stack10001", coded(3, &j2k).bytes()),
            ],
        ),
    ]
}

/// Every level, its geometry, the properties, the associated images, the data regions and
/// windows of every level, cold and warm, equal to the recorded answers; from files and, with
/// the feature, from a store.
#[test]
fn vsi_reads_as_recorded() {
    for (name, vsi, stacks) in golden_cases() {
        let (p, d) = write(&format!("golden-{name}"), &vsi, &stacks);
        same_as_recorded(&p, &d, "s.vsi");
    }
}

fn same_as_recorded(p: &Path, d: &TempDir, key: &str) {
    golden_summary!("vsi", p);
    let gold = golden!("vsi", p).unwrap();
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
        assert_eq!(geo(s.levels()), want, "{how} {}", p.display());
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
        for l in 0..want.len() {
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
        }
        for pass in ["cold", "warm"] {
            for (l, &(w, h, ..)) in want.iter().enumerate() {
                let (w, h) = (w as i64, h as i64);
                for (x, y, rw, rh) in [
                    (0, 0, w.min(2048) as u32, h.min(2048) as u32),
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

/// The files below `d` in a new store in memory on `engine`; the location of `key`.
#[cfg(feature = "object-store")]
fn in_store(engine: &Engine, d: &TempDir, key: &str) -> crate::Location {
    use std::sync::Arc;

    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    use crate::core::task::block_on;

    fn walk(dir: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) {
        for f in std::fs::read_dir(dir).unwrap() {
            let f = f.unwrap();
            let name = f.file_name().into_string().unwrap();
            let rel = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if f.file_type().unwrap().is_dir() {
                walk(&f.path(), &rel, out);
            } else {
                out.push((rel, f.path()));
            }
        }
    }
    let mem = Arc::new(InMemory::new());
    let mut files = Vec::new();
    walk(&d.0, "", &mut files);
    for (rel, path) in files {
        let bytes = std::fs::read(path).unwrap();
        block_on(mem.put(&ObjPath::from(rel.as_str()), bytes.into())).unwrap();
    }
    let store: Arc<dyn ObjectStore> = mem;
    let host = format!("mem://vsi-{}", d.0.file_name().unwrap().to_str().unwrap());
    let host = host.replace(['_', '.'], "-").to_lowercase();
    engine.remotes().with_client(&host, store).unwrap();
    crate::Location::Url(format!("{host}/{key}"))
}

// --- damaged files, failed steps ---

/// The files of a VSI of two stacks with JPEG 2000 tiles in the slide's stack, a TIFF holding
/// the macro and the label: (path, bytes).
fn two_stacks() -> Vec<(&'static str, Vec<u8>)> {
    let j2k = codec_tiles(include_bytes!(
        "../../../../lamelle-testkit/data/codec/j2k-rgb.bin"
    ));
    let vsi = tiff_dirs(&[
        Dir::rgb(32, 32, 16, 1),
        Dir::rgb(16, 16, 16, 2),
        Dir::rgb(8, 8, 8, 4),
    ]);
    vec![
        ("s.vsi", vsi),
        ("_s_/stack1/frame_t.ets", Ets::default().bytes()),
        ("_s_/stack10001/frame_t.ets", coded(3, &j2k).bytes()),
    ]
}

/// Damaged copies of a VSI (a few bytes changed in the first 4 KiB of one file, or one file
/// cut): opened and read at every level, an error or pixels, never a panic.
#[test]
fn damaged_vsi_fails_cleanly() {
    // under AddressSanitizer, a fifth of the cases: they are minutes there
    let cases = if cfg!(lamelle_asan) { 120 } else { 600 };
    crate::formats::restart_damage::run(&two_stacks(), "s.vsi", 1 << 12, cases, 0x5eed_0f51);
}

/// Each open, listing and awaited read of the open failing in turn: an error or, for an
/// overview stack, the slide without it; never a panic.
#[test]
fn each_failed_step_of_an_open_is_an_error() {
    let steps = crate::formats::restart_damage::fail_each_step(&two_stacks(), "s.vsi");
    // the main file and its head, the tree, two listings, two ETS files of three reads each,
    // the TIFF directories
    assert!(steps >= 12, "{steps}");
}

/// The real slide of the test data (`fmt/vsi0.vsi`, OpenSlide's Olympus OS-2: two stacks,
/// JPEG tiles), its files linked into a directory of their own (`TMPDIR` on the data's file
/// system): as recorded, from files and from a store.
#[test]
#[ignore = "a real slide: LAMELLE_TEST_DATA with fmt/vsi0.vsi and fmt/_vsi0_"]
fn real_vsi_reads_as_recorded() {
    let src = lamelle_testkit::slides::slide("fmt/vsi0.vsi");
    let data = src.parent().unwrap().join("_vsi0_");
    let d = TempDir::new("vsi-real");
    let link = |from: &Path, to: &Path| {
        std::fs::hard_link(from, to).unwrap_or_else(|e| {
            panic!(
                "{}: {e} (TMPDIR on the data's file system?)",
                from.display()
            )
        });
    };
    link(&src, &d.0.join("vsi0.vsi"));
    for stack in std::fs::read_dir(&data).unwrap() {
        let stack = stack.unwrap();
        let to = d.0.join("_vsi0_").join(stack.file_name());
        std::fs::create_dir_all(&to).unwrap();
        for f in std::fs::read_dir(stack.path()).unwrap() {
            let f = f.unwrap();
            link(&f.path(), &to.join(f.file_name()));
        }
    }
    same_as_recorded(&d.0.join("vsi0.vsi"), &d, "vsi0.vsi");
}

// --- bounds and stack sizes ---

/// The slide's stack (stack10001, a tile table of 360 bytes) over `tile_table_bytes` (300), an
/// overview read before it under it (288 bytes, charged to the same budget): the open fails on the
/// limit, as a limit fails an open; it does not open the overview as the slide.
#[test]
fn a_slide_stack_over_the_table_bytes_fails_the_open() {
    let mut big = Ets::default();
    big.tiles.extend([tile(0, 3, 0), tile(0, 3, 1)]);
    let (p, _d) = write(
        "table-bytes",
        b"II*\0",
        &[
            ("stack1", Ets::default().bytes()),
            ("stack10001", big.bytes()),
        ],
    );
    let open = |ttb| {
        let limits = crate::Limits {
            tile_table_bytes: ByteSize::bytes(ttb),
            ..Default::default()
        };
        engine().open_with(
            p.as_path(),
            crate::OpenOptions::default().with_limits(limits),
        )
    };
    assert_eq!(Slide(open(1 << 30).unwrap()).dimensions(), (16, 8));
    match open(300) {
        Err(Error::LimitExceeded { limit, value, max }) => {
            assert_eq!(
                (limit, value, max),
                (crate::core::error::Limit::TileTableBytes, 288 + 360, 300)
            );
        }
        Ok(s) => panic!("opened as {:?}", Slide(s).dimensions()),
        Err(e) => panic!("{e}"),
    }
}

/// A `.vsi` holding only a tag tree: one image of each size of `sizes`, each closed (2109).
fn vsi_tree_of(sizes: &[(i32, i32)]) -> Vec<u8> {
    let mut fields: Vec<(u32, i32, Vec<u8>)> = Vec::new();
    for &(w, h) in sizes {
        let rect: Vec<u8> = [0, 0, w, h].iter().flat_map(|v| v.to_le_bytes()).collect();
        fields.extend([
            (0, 2002, Vec::new()),
            (0, 2018, Vec::new()),
            (3, 2053, rect),
            (0, 2109, Vec::new()),
        ]);
    }
    let mut d = b"II*\0\0\0\0\0".to_vec();
    d.extend_from_slice(&[24, 0, 0, 0, 0, 0, 0, 0]);
    d.extend_from_slice(&24i64.to_le_bytes());
    d.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    let n = fields.len();
    for (i, (kind, tag, payload)) in fields.iter().enumerate() {
        let next = if i + 1 == n {
            0
        } else {
            (d.len() + 16 + payload.len() - 8) as u32
        };
        d.extend_from_slice(&kind.to_le_bytes());
        d.extend_from_slice(&tag.to_le_bytes());
        d.extend_from_slice(&next.to_le_bytes());
        d.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        d.extend_from_slice(payload);
    }
    d.extend_from_slice(&[0; 32]);
    d
}

/// Two stacks of one tile grid (3 x 2) and two tag tree images that
/// both fit it (10 x 7, then 12 x 8): each stack claims its own image, in the order of the
/// stacks, so the slide's stack (stack10002, the larger) is sized by the second image, as
/// recorded.
#[test]
fn two_stacks_of_one_grid_claim_two_images() {
    let mut larger = Ets::default();
    larger.tiles.push(tile(2, 0, 0));
    let (p, _d) = write(
        "two-images",
        &vsi_tree_of(&[(10, 7), (12, 8)]),
        &[
            ("stack10001", Ets::default().bytes()),
            ("stack10002", larger.bytes()),
        ],
    );
    let s = Slide::open(&p).unwrap();
    assert_eq!(s.dimensions(), (12, 8));
    golden_summary!("vsi", &p);
    let gold = golden!("vsi", &p).unwrap();
    assert_eq!(gold.dimensions(), (12, 8));
}

/// A directory in memory whose opens of the file `fail` fail with `error`.
struct FailOpen {
    inner: crate::core::io::MemDir,
    fail: &'static str,
    error: fn() -> std::io::Error,
}

impl crate::core::io::Dir for FailOpen {
    fn open<'a>(
        &'a self,
        path: &'a str,
    ) -> crate::core::io::BoxFut<'a, crate::Result<std::sync::Arc<dyn crate::core::io::Blob>>> {
        Box::pin(async move {
            if path == self.fail {
                return Err(Error::Io((self.error)()));
            }
            self.inner.open(path).await
        })
    }

    fn list<'a>(
        &'a self,
        path: &'a str,
        max: usize,
    ) -> crate::core::io::BoxFut<'a, crate::Result<Vec<crate::core::io::Entry>>> {
        self.inner.list(path, max)
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> crate::core::io::BoxFut<'a, crate::Result<bool>> {
        self.inner.is_dir(path)
    }
}

/// The ETS file of an overview stack the storage cannot open (a
/// fault of the disk, no descriptor left) fails the open, as the slide's stack does; skipped,
/// the slide would open or not by chance. One that is gone is skipped.
#[rstest]
#[case::a_disk_fault(|| std::io::Error::other("a fault of the disk"), false)]
#[case::no_descriptor_left(|| std::io::Error::from_raw_os_error(24), false)]
#[case::gone(|| std::io::Error::from(std::io::ErrorKind::NotFound), true)]
fn an_overview_stack_the_storage_cannot_open_fails_the_open(
    #[case] error: fn() -> std::io::Error,
    #[case] opens: bool,
) {
    let mut inner = crate::core::io::MemDir::new();
    for (n, b) in two_stacks() {
        inner = inner.with(n, b).unwrap();
    }
    let dir = FailOpen {
        inner,
        fail: "_s_/stack1/frame_t.ets",
        error,
    };
    let got = engine().open(crate::Location::Dir(
        std::sync::Arc::new(dir),
        "s.vsi".into(),
    ));
    match got {
        Ok(s) => assert!(opens, "opened as {:?}", Slide(s).dimensions()),
        Err(e) => {
            assert!(!opens, "{e}");
            assert!(
                matches!(&e, Error::Io(io) if io.kind() == error().kind()),
                "{e}"
            );
        }
    }
}

/// The VSI fuzz seed: the first case of the golden comparison, in the fuzz target's
/// layout (its stacks `stack1` and `stack10001`).
#[cfg(feature = "fuzzing")]
#[test]
#[ignore = "writes the fuzz seeds: LAMELLE_FUZZ_SEEDS=<dir>"]
fn write_fuzz_seed() {
    let (_, vsi, stacks) = golden_cases().into_iter().next().unwrap();
    let mut files = vec![("s.vsi".to_string(), vsi)];
    for (stack, b) in stacks {
        files.push((format!("_s_/{stack}/frame_t.ets"), b));
    }
    let input = crate::fuzzing::bundle_input("vsi", &files);
    crate::fuzzing::write_fuzz_seed("vsi", "golden-case", &input);
}
