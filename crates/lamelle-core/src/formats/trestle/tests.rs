//! The Trestle driver: slides written here, the Trestle cases of the TIFF vendors, sequential
//! TIFF reads and damaged files; the OpenSlide samples of this machine against the golden
//! tables.

use lamelle_testkit::{
    slides::{MACRO_JPEG, TempDir, slide, tiled_tiff_strings},
    tiff::{Ent, W, px, with, write},
};
use rstest::rstest;

use crate::{
    ByteSize,
    api::{Engine, Slide},
    core::{
        error::{Error, ErrorKind, Limit},
        limits::Limits,
        source::Vendor,
    },
};

const SOFTWARE: u16 = 305;
const DESCRIPTION: u16 = 270;

fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// 3 x 3 tiles of 16 in a 40 x 44 image, overlapping by `ox` x `oy`; pixel (x, y) of tile (c, r)
/// holds (level x, level y, tile number): the tile number tells which tile shows a pixel.
fn trestle(software: &str, desc: &str, ox: u32, oy: u32) -> Vec<u8> {
    let t = 16;
    tiled_tiff_strings(
        40,
        44,
        t,
        &[(DESCRIPTION, desc), (SOFTWARE, software)],
        |c, r| {
            let mut d = Vec::new();
            for y in 0..t {
                for x in 0..t {
                    let (lx, ly) = (c * (t - ox) + x, r * (t - oy) + y);
                    d.extend_from_slice(&[lx as u8, ly as u8, (r * 3 + c) as u8]);
                }
            }
            d
        },
    )
}

fn write_slide(name: &str, bytes: &[u8]) -> (std::path::PathBuf, TempDir) {
    let dir = TempDir::new(&format!("trestle-{name}"));
    let p = dir.0.join("slide.tif");
    std::fs::write(&p, bytes).unwrap();
    (p, dir)
}

/// The last of the `n` tiles of `size` placed every `size - overlap` that covers `v`.
fn last_covering(v: u32, size: u32, overlap: u32, n: u32) -> u32 {
    (0..n).rfind(|&i| v >= i * (size - overlap)).unwrap()
}

fn sizes(s: &Slide) -> Vec<(u64, u64)> {
    s.levels().iter().map(|l| (l.width, l.height)).collect()
}

fn names(s: &Slide) -> Vec<&str> {
    s.associated().iter().map(|a| a.name.as_str()).collect()
}

#[test]
fn overlapping_tiles_bottom_right_wins() {
    let desc = "Background Color=E0E0E1;White Balance=FF0000; Objective Power = 20 ;\
                OverlapsXY=4 3 0 0;Scanner=x=y;";
    let (p, _d) = write_slide("overlap", &trestle("MedScan 2.0", desc, 4, 3));
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "trestle");
    assert_eq!(s.info().vendor, Some(Vendor::Trestle));
    // 40 - 2 * 4, 44 - 2 * 3
    assert_eq!(sizes(&s), [(32, 38)]);
    assert_eq!(
        (s.levels()[0].tile_width, s.levels()[0].tile_height),
        (12, 13)
    );
    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "trestle");
    assert_eq!(props["trestle.Objective Power"], "20");
    assert_eq!(props["openslide.objective-power"], "20");
    assert_eq!(props["openslide.background-color"], "E0E0E1");
    assert_eq!(props["trestle.Scanner"], "x=y");
    assert_eq!(props["tiff.Software"], "MedScan 2.0");
    assert_eq!(props["openslide.comment"], desc);
    assert_eq!(s.info().objective_power, Some(20.0));
    assert_eq!(s.info().background, [0xe0, 0xe0, 0xe1]);
    assert!(s.associated().is_empty());

    let img = s
        .read(crate::ReadRequest::at_level(0, -2, -1, 36, 41))
        .unwrap();
    let data = img.as_bytes();
    for y in 0..41i64 {
        for x in 0..36i64 {
            let (lx, ly) = (x - 2, y - 1);
            let px = &data[((y * 36 + x) * 3) as usize..][..3];
            if lx < 0 || ly < 0 || lx >= 32 || ly >= 38 {
                continue;
            }
            let c = last_covering(lx as u32, 16, 4, 3);
            let r = last_covering(ly as u32, 16, 3, 3);
            assert_eq!(
                px,
                [lx as u8, ly as u8, (r * 3 + c) as u8],
                "pixel {lx},{ly}"
            );
        }
    }
    // outside the level too, as recorded
    golden_summary!("trestle", &p);
    let golden = golden!("trestle", &p).unwrap();
    assert_eq!(
        data,
        &golden.read_region(0, -2, -1, 36, 41).unwrap().data[..]
    );
    // a window inside one overlap band, and one on a corner where four tiles meet
    for (x, y, w, h) in [(13, 5, 2, 7), (11, 12, 3, 3)] {
        let part = s.read(crate::ReadRequest::at_level(0, x, y, w, h)).unwrap();
        let data = part.as_bytes();
        for yy in 0..i64::from(h) {
            for xx in 0..i64::from(w) {
                let (lx, ly) = ((x + xx) as u32, (y + yy) as u32);
                let (c, r) = (last_covering(lx, 16, 4, 3), last_covering(ly, 16, 3, 3));
                assert_eq!(
                    &data[((yy * i64::from(w) + xx) * 3) as usize..][..3],
                    [lx as u8, ly as u8, (r * 3 + c) as u8]
                );
            }
        }
    }
}

#[test]
fn without_overlaps_a_plain_grid() {
    let (p, _d) = write_slide("plain", &trestle("MedScan", "Objective Power=10.5", 0, 0));
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "trestle");
    assert_eq!(sizes(&s), [(40, 44)]);
    // not an integer: no objective power, as OpenSlide
    assert!(!s.properties().contains_key("openslide.objective-power"));
    let img = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 44))
        .unwrap();
    assert_eq!(&img.as_bytes()[(43 * 40 + 39) * 3..][..3], [39, 43, 8]);
}

/// An objective power of 0 or below is none; the properties keep it.
#[rstest]
#[case::zero("0")]
#[case::negative("-1")]
fn an_objective_power_that_is_not_positive_is_none(#[case] power: &str) {
    let desc = format!("Objective Power={power}");
    let (p, _d) = write_slide("power", &trestle("MedScan", &desc, 0, 0));
    let s = engine().open(&p).unwrap();
    assert_eq!(s.properties()["openslide.objective-power"], power);
    assert_eq!(s.info().objective_power, None);
}

#[test]
fn other_software_is_generic_tiff() {
    let (p, _d) = write_slide("other", &trestle("Other 1.0", "OverlapsXY=4 3", 4, 3));
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "generic-tiff");
    assert_eq!(sizes(&s), [(40, 44)]);
}

#[test]
fn overlaps_as_large_as_tiles_are_refused() {
    let (p, _d) = write_slide("bad", &trestle("MedScan", "OverlapsXY=16 0", 0, 0));
    let e = engine().open(&p).err().unwrap();
    assert!(
        e.to_string().contains("overlaps 16x0 of 16x16 tiles"),
        "{e}"
    );
}

/// The macro image is `<name>.Full` beside the slide, when it starts as a JPEG: a damaged one
/// is listed and fails to read alone; a file that is not a JPEG is no macro.
#[rstest]
#[case::jpeg(Some(MACRO_JPEG.to_vec()), Some(Ok((24, 16))))]
#[case::damaged_jpeg(Some([&[0xffu8, 0xd8][..], &[0x55; 64]].concat()), Some(Err(())))]
#[case::cut_jpeg(Some(MACRO_JPEG[..40].to_vec()), Some(Err(())))]
#[case::not_a_jpeg(Some(b"GIF89a....".to_vec()), None)]
#[case::empty(Some(Vec::new()), None)]
#[case::one_byte(Some(vec![0xff]), None)]
#[case::absent(None, None)]
fn macro_beside_the_slide(
    #[case] full: Option<Vec<u8>>,
    #[case] want: Option<Result<(u32, u32), ()>>,
) {
    let (p, d) = write_slide("macro", &trestle("MedScan", "OverlapsXY=0 0", 0, 0));
    if let Some(b) = full {
        std::fs::write(d.0.join("slide.Full"), b).unwrap();
    }
    let s = engine().open(&p).unwrap();
    let want_names: &[&str] = if want.is_some() { &["macro"] } else { &[] };
    assert_eq!(names(&s), want_names);
    match want {
        Some(Ok(size)) => {
            let m = s.read_associated("macro").unwrap();
            assert_eq!((m.width(), m.height()), size);
            assert_eq!(m.as_bytes().len(), 24 * 16 * 3);
            golden_summary!("trestle", &p);
            let gold = golden!("trestle", &p).unwrap();
            assert_eq!(
                m.as_bytes(),
                &gold.read_associated_image("macro").unwrap().data[..]
            );
        }
        Some(Err(())) => {
            let e = s.read_associated("macro").unwrap_err();
            assert!(
                matches!(
                    e,
                    Error::Decode { .. } | Error::Corrupt { .. } | Error::Shared(_)
                ),
                "{e}"
            );
        }
        None => assert!(matches!(
            s.read_associated("macro"),
            Err(Error::NoAssociatedImage(_))
        )),
    }
    let img = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 44))
        .unwrap();
    assert_eq!(&img.as_bytes()[(43 * 40 + 39) * 3..][..3], [39, 43, 8]);
}

/// A directory in memory whose `.Full` files fail to open with `fault`.
struct FullFails {
    dir: crate::core::io::MemDir,
    fault: fn() -> Error,
}

impl crate::Dir for FullFails {
    fn open<'a>(
        &'a self,
        path: &'a str,
    ) -> crate::BoxFut<'a, crate::Result<std::sync::Arc<dyn crate::Blob>>> {
        if path.ends_with(".Full") {
            let e = (self.fault)();
            return Box::pin(async move { Err(e) });
        }
        self.dir.open(path)
    }

    fn list<'a>(
        &'a self,
        path: &'a str,
        max: usize,
    ) -> crate::BoxFut<'a, crate::Result<Vec<crate::Entry>>> {
        self.dir.list(path, max)
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> crate::BoxFut<'a, crate::Result<bool>> {
        self.dir.is_dir(path)
    }
}

/// The macro file failing to open: a fault of the storage fails the open (it may read next
/// time); a file that is not there, or refused, is no macro.
#[rstest]
#[case::disk_fault(|| std::io::Error::other("disk on fire").into(), Some(ErrorKind::Retryable))]
#[case::timeout(
    || crate::StorageError::of(crate::StorageClass::Timeout, "s3://b/slide.Full").into(),
    Some(ErrorKind::Retryable)
)]
#[case::absent(|| std::io::Error::from(std::io::ErrorKind::NotFound).into(), None)]
#[case::refused(|| std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(), None)]
fn a_storage_fault_on_the_macro_fails_the_open(
    #[case] fault: fn() -> Error,
    #[case] fails: Option<ErrorKind>,
) {
    let dir = crate::core::io::MemDir::new()
        .with("slide.tif", trestle("MedScan", "OverlapsXY=0 0", 0, 0))
        .unwrap()
        .with("slide.Full", MACRO_JPEG.to_vec())
        .unwrap();
    let dir = std::sync::Arc::new(FullFails { dir, fault });
    let got = engine().open(crate::Location::Dir(dir, "slide.tif".into()));
    match fails {
        Some(kind) => {
            let e = got.err().expect("opened");
            assert_eq!(e.kind(), kind, "{e}");
        }
        None => {
            let s = got.unwrap();
            assert_eq!(s.info().flavor, "trestle");
            assert!(names(&s).is_empty());
        }
    }
}

/// A macro file larger than `tile_bytes` is listed, and each read of it fails on the limit.
#[test]
fn a_macro_past_the_tile_limit_fails_when_read() {
    let (p, d) = write_slide("big-macro", &trestle("MedScan", "OverlapsXY=0 0", 0, 0));
    std::fs::write(d.0.join("slide.Full"), MACRO_JPEG).unwrap();
    let limits = Limits {
        tile_bytes: ByteSize::bytes(MACRO_JPEG.len() as u64 - 1),
        ..Limits::DEFAULT
    };
    let e = Engine::builder().limits(limits).build().unwrap();
    let s = e.open(&p).unwrap();
    assert_eq!(names(&s), ["macro"]);
    let e = s.read_associated("macro").unwrap_err();
    assert!(e.to_string().contains("limits.tile_bytes"), "{e}");
}

/// A 64 x 48 level of 16-pixel tiles with `tags` and its 32 x 24 half.
fn two_levels(tags: Vec<Ent>) -> Vec<u8> {
    let mut w = W::classic();
    let mut e0 = w.rgb_tiled(64, 48, 16, px);
    for t in tags {
        e0 = with(e0, t);
    }
    let e1 = w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y));
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    w.finish()
}

fn ascii(tag: u16, s: &str) -> Ent {
    W::classic().ascii(tag, s)
}

/// `tests/tiff_vendors.rs`: Trestle overlaps, each smaller than the tile; values that do not
/// parse are 0.
#[rstest]
#[case::zero("0 0 0 0", Ok((64, 48)))]
#[case::one_pixel("1 1 0 0", Ok((64 - 3, 48 - 2)))]
#[case::largest("15 15 0 0", Err("downsamples out of order"))]
#[case::unparsable("x y", Ok((64, 48)))]
#[case::huge_unparsable("99999999999999999999999 0", Ok((64, 48)))]
#[case::a_whole_tile("16 0", Err("overlaps 16x0 of 16x16 tiles"))]
#[case::u64_max("18446744073709551615 0", Err("overlaps 18446744073709551615x0"))]
#[case::second_level("0 0 16 16", Err("directory 1: overlaps 16x16"))]
// runs of spaces and tabs separate one value: the pairs do not shift
#[case::two_spaces("1  1 0 0", Ok((64 - 3, 48 - 2)))]
#[case::tab_and_spaces("1 \t 1\t0   0 ", Ok((64 - 3, 48 - 2)))]
#[case::two_spaces_before_second_level("0 0  16 16", Err("directory 1: overlaps 16x16"))]
fn trestle_overlaps(#[case] overlaps: &str, #[case] want: Result<(u64, u64), &str>) {
    let desc = format!("Background Color=FFFFFF;OverlapsXY={overlaps}");
    let bytes = two_levels(vec![ascii(305, "MedScan"), ascii(270, &desc)]);
    let (p, _dir) = write("t.tif", &bytes);
    match want {
        Ok(size) => {
            let s = engine().open(&p).unwrap();
            assert_eq!(s.info().flavor, "trestle");
            assert_eq!(sizes(&s)[0], size);
            assert_eq!(s.properties()["openslide.background-color"], "FFFFFF");
        }
        Err(want) => {
            let e = engine().open(&p).err().unwrap();
            assert!(
                matches!(&e, Error::Corrupt(c) if c.to_string().contains(want)),
                "{e}"
            );
        }
    }
}

const APERIO: &str =
    "Aperio Image Library v12.0.15\r\n64x48 [0,0 64x48] (16x16) RAW|AppMag = 20|MPP = 0.5";

/// `tests/tiff_vendors.rs`: Trestle before Aperio (OpenSlide's order); a first directory without
/// a description, or a stripped directory, is not Trestle's. `tests/tiff_sequential.rs`: the
/// levels of a Trestle without overlaps read tile by tile, also across the level's edges.
#[rstest]
#[case::trestle_over_aperio(vec![ascii(270, APERIO), ascii(305, "MedScan")], "trestle")]
#[case::no_description(vec![ascii(305, "MedScan")], "generic-tiff")]
#[case::tiff_sequential(
    vec![ascii(305, "MedScan"), ascii(270, "Objective Power=20;OverlapsXY=0 0 0 0")],
    "trestle"
)]
fn the_first_matching_vendor_wins(#[case] tags: Vec<Ent>, #[case] flavor: &str) {
    let (p, _dir) = write("detect.tif", &two_levels(tags));
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, flavor);
    assert_eq!(sizes(&s), [(64, 48), (32, 24)]);
    for (level, scale) in [(0, 1), (1, 2)] {
        for (x, y, w, h) in [(0, 0, 64, 48), (-5, 7, 80, 50)] {
            let img = s
                .read(crate::ReadRequest::at_level(level, x, y, w, h))
                .unwrap();
            let lw = 64 / scale;
            let lh = 48 / scale;
            for (i, got) in img.as_bytes().chunks(3).enumerate() {
                let (gx, gy) = (x + (i as i64 % i64::from(w)), y + (i as i64 / i64::from(w)));
                let want = if gx < 0 || gy < 0 || gx >= lw || gy >= lh {
                    [255; 3]
                } else {
                    px(gx as u32 * scale as u32, gy as u32 * scale as u32)
                };
                assert_eq!(got, want, "level {level} pixel {gx},{gy}");
            }
        }
    }
}

/// A stripped directory among the levels: not Trestle (every directory must be tiled).
#[test]
fn a_stripped_directory_is_not_trestle() {
    let mut w = W::classic();
    let mut e0 = w.rgb_tiled(64, 48, 16, px);
    for t in [ascii(305, "MedScan"), ascii(270, "OverlapsXY=0 0")] {
        e0 = with(e0, t);
    }
    let data: Vec<u8> = (0..4 * 3 * 3).map(|i| i as u8).collect();
    let at = w.blob(&data);
    let mut e1 = w.rgb_tags(4, 3);
    for t in [w.long(273, at as u32), w.long(279, data.len() as u32)] {
        e1 = with(e1, t);
    }
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    let (p, _dir) = write("strips.tif", &w.finish());
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "generic-tiff");
}

/// The items of the placed levels and their spatial indices are charged against
/// `tile_table_bytes` before they are made: a slide whose levels hold more tiles than that
/// refuses to open, as does a budget of the items alone; one within it opens.
#[test]
fn placed_items_are_bounded_by_the_table_limit() {
    use crate::formats::placed::{ITEM_BYTES, index_roof};
    let bytes = two_levels(vec![
        ascii(305, "MedScan"),
        ascii(270, "OverlapsXY=1 1 0 0"),
    ]);
    let (p, _dir) = write("items.tif", &bytes);
    // 4 x 3 tiles and 2 x 2 tiles: 16 items
    let at = |n: u64| Limits {
        tile_table_bytes: ByteSize::bytes(n * ITEM_BYTES),
        ..Limits::DEFAULT
    };
    let open = |l: Limits| Engine::builder().limits(l).build().unwrap().open(&p);
    for n in [15, 16 + 1] {
        let e = open(at(n)).err().unwrap();
        assert!(
            matches!(
                e,
                Error::LimitExceeded {
                    limit: Limit::TileTableBytes,
                    ..
                }
            ),
            "{e}"
        );
    }
    // the items and their indices, then the level's tile table when read (16 bytes a tile)
    let mut room = at(16 + 1);
    room.tile_table_bytes = ByteSize::bytes(room.tile_table_bytes.as_bytes() + index_roof(16, 2));
    let s = open(room).unwrap();
    assert_eq!(sizes(&s), [(61, 46), (32, 24)]);
}

/// Each placed level charges three items a tile (the list the driver
/// grows by doubling, and the level's `Arc<[Placed]>`), then its spatial index, each before it
/// is made. The open's charges, read one check at a time (a budget refuses at the first check
/// past it and names that check's value), step by exactly those.
#[test]
fn each_level_charges_three_items_a_tile_then_its_index() {
    use crate::core::source::{Layout, Placed, SpatialIndex};
    assert_eq!(size_of::<Placed>(), 48);
    let bytes = two_levels(vec![
        ascii(305, "MedScan"),
        ascii(270, "OverlapsXY=1 1 0 0"),
    ]);
    let (p, _dir) = write("charges.tif", &bytes);
    let open = |max: u64| {
        Engine::builder()
            .limits(Limits {
                tile_table_bytes: ByteSize::bytes(max),
                ..Limits::DEFAULT
            })
            .build()
            .unwrap()
            .open(&p)
    };
    let mut charges = Vec::new();
    let s = loop {
        let max = charges.last().copied().unwrap_or(1);
        match open(max) {
            Err(Error::LimitExceeded {
                limit: Limit::TileTableBytes,
                value,
                ..
            }) => {
                assert!(
                    value > max && charges.len() < 100,
                    "{value} after {charges:?}"
                );
                charges.push(value);
            }
            Err(e) => panic!("{e}"),
            Ok(s) => break s,
        }
    };
    let steps: Vec<u64> = charges
        .iter()
        .scan(0, |before, &c| Some(c - std::mem::replace(before, c)))
        .collect();
    let mut levels = 0;
    for level in &s.state().desc.images[0].levels {
        let Layout::Placed { items, .. } = &level.layout else {
            continue;
        };
        let want = [items.len() as u64 * 3 * 48, SpatialIndex::bytes_for(items)];
        assert!(
            steps.windows(2).any(|w| w == want),
            "{want:?} not in {steps:?}"
        );
        levels += 1;
    }
    assert_eq!(levels, 2);
}

/// A Trestle of one directory of `n` x `n` tiles of `tile` pixels, its tile tables declared
/// (`n` x `n` entries) but not in the file: some 200 bytes.
fn many_tiles(n: u32, tile: u32) -> Vec<u8> {
    let mut w = W::classic();
    let side = n * tile;
    let mut e = w.rgb_tags(side, side);
    for t in [
        w.ascii(SOFTWARE, "MedScan"),
        w.ascii(DESCRIPTION, "OverlapsXY=0 0;Objective Power=20"),
        w.long(322, tile),
        w.long(323, tile),
        W::raw(324, 4, u64::from(n) * u64::from(n), 8),
        W::raw(325, 4, u64::from(n) * u64::from(n), 8),
    ] {
        e = with(e, t);
    }
    let d = w.ifd(&e);
    w.set_first(d);
    w.finish()
}

/// The process's peak resident memory, KiB (Linux).
#[cfg(target_os = "linux")]
fn peak_kib() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    let l = s.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    l.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// Tiles of 4,096 pixels sit in 64 of the spatial index's buckets
/// each, and the index is charged with the items before it is built. 300 x 300 such tiles
/// from a 218-byte file took 673 MiB at open, charged 6 MiB (600 x 600: 2.6 GiB; 1,200 x
/// 1,200 aborted): the default budget refuses them now, in little memory (500 x 500 here: a
/// 32-bit target's smaller index takes 300 x 300 in). 100 x 100 open, in no more memory than
/// they are charged.
#[rstest]
#[case::refused(500, false)]
#[case::opens(100, true)]
#[timeout(std::time::Duration::from_secs(60))]
fn the_spatial_index_is_charged_before_it_is_built(#[case] n: u32, #[case] opens: bool) {
    use crate::{
        core::{geom::Size, source::SpatialIndex},
        formats::placed::ITEM_BYTES,
    };
    let tile = 4096;
    let bytes = many_tiles(n, tile);
    assert!(bytes.len() < 256, "{}", bytes.len());
    let (p, _dir) = write("many.tif", &bytes);
    let side = u64::from(n * tile);
    let items = super::reader::items(
        Size { w: tile, h: tile },
        (0, 0),
        u64::from(n),
        u64::from(n),
        (side, side),
    );
    let charged = items.len() as u64 * ITEM_BYTES + SpatialIndex::bytes_for(&items);
    drop(items);
    let e = engine();
    #[cfg(target_os = "linux")]
    let before = peak_kib();
    let got = e.open(&p);
    #[cfg(target_os = "linux")]
    let grew = (peak_kib().saturating_sub(before)) << 10;
    if opens {
        assert_eq!(got.unwrap().info().flavor, "trestle");
        // Not under AddressSanitizer: its shadow memory, redzones and quarantine of freed
        // blocks grow the peak by over half (93 MiB natively, 147 MiB under it, the same code)
        #[cfg(all(target_os = "linux", not(lamelle_asan)))]
        assert!(grew <= charged, "{grew} bytes > {charged} charged");
    } else {
        let e = got.err().unwrap();
        assert!(
            matches!(
                e,
                Error::LimitExceeded {
                    limit: Limit::TileTableBytes,
                    ..
                }
            ),
            "{e}"
        );
        assert!(
            charged > Limits::DEFAULT.tile_table_bytes.as_bytes(),
            "{charged}"
        );
        #[cfg(target_os = "linux")]
        assert!(grew < 64 << 20, "{grew} bytes");
    }
}

/// Tiles of 8,192 pixels sit in over 64 of the index's buckets of
/// 512, and were kept in one list that every read copied and tested whole. 2,000 x 2,000 of
/// them, from a 218-byte file, opened within the default budget, then each 256-pixel read took
/// 112 ms and allocated 32 MB. They sit in a coarser grid now, charged as such: that file is
/// refused at open, and a read of 300 x 300 of them looks at the few tiles under it.
#[rstest]
#[case::refused(2000, false)]
#[case::opens(300, true)]
#[timeout(std::time::Duration::from_secs(120))]
fn a_read_looks_only_at_the_large_tiles_under_it(#[case] n: u32, #[case] opens: bool) {
    use crate::core::{geom::Rect, source::Layout};
    let tile = 8192;
    let bytes = many_tiles(n, tile);
    assert!(bytes.len() < 256, "{}", bytes.len());
    let (p, _dir) = write("large.tif", &bytes);
    let got = engine().open(&p);
    if !opens {
        let e = got.err().unwrap();
        assert!(
            matches!(
                e,
                Error::LimitExceeded {
                    limit: Limit::TileTableBytes,
                    ..
                }
            ),
            "{e}"
        );
        return;
    }
    let s = got.unwrap();
    let Layout::Placed { spatial, .. } = &s.state().desc.images[0].levels[0].layout else {
        panic!("level 0 not placed");
    };
    let side = i64::from(n * tile);
    for at in [0, 100, 4000, 8100, side / 2 - 128, side - 256] {
        let rect = Rect::new(at, at, 256, 256);
        let looked = spatial.looked_at(rect);
        assert!((1..=4).contains(&looked), "{rect:?}: {looked} items");
        // the tiles under the window: 1, or 2 x 2 where it crosses tile edges
        let hits = spatial.query(rect, u64::MAX).unwrap().count();
        assert!([1, 2, 4].contains(&hits), "{rect:?}: {hits}");
    }
}

/// `tests/robustness.rs`: a Trestle TIFF small enough for its directory and description to sit
/// in the damaged head (the description gives the tile overlaps, a damaged one any overlap):
/// damaged anywhere, it fails cleanly; each awaited step of its open failing in turn too.
#[test]
fn damaged_trestle_fails_cleanly() {
    use crate::formats::restart_damage::{fail_each_step, run};
    let t = 16;
    let bytes = tiled_tiff_strings(
        32,
        24,
        t,
        &[(270, "Objective Power=20;OverlapsXY=4 3"), (305, "MedScan")],
        |c, r| vec![(c * 16 + r) as u8; (t * t * 3) as usize],
    );
    run(
        &[("trestle.tif", bytes.clone())],
        "trestle.tif",
        1000,
        1000,
        0x2545_f491,
    );
    let files = [
        ("trestle.tif", bytes),
        ("trestle.Full", MACRO_JPEG.to_vec()),
    ];
    assert!(fail_each_step(&files, "trestle.tif") > 0);
}

/// From a store, the macro image beside the file is found through the same store.
#[cfg(feature = "object-store")]
#[test]
fn a_store_finds_the_macro_beside_the_file() {
    use std::sync::Arc;

    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    use crate::core::task::block_on;

    let mem = Arc::new(InMemory::new());
    let bytes = trestle("MedScan", "OverlapsXY=4 3 0 0", 4, 3);
    block_on(mem.put(&ObjPath::from("d/s.tif"), bytes.clone().into())).unwrap();
    block_on(mem.put(&ObjPath::from("d/s.Full"), MACRO_JPEG.to_vec().into())).unwrap();
    let engine = engine();
    let store: Arc<dyn ObjectStore> = mem;
    engine
        .remotes()
        .with_client("mem://trestle", store)
        .unwrap();
    let s = engine
        .open(crate::Location::Url("mem://trestle/d/s.tif".into()))
        .unwrap();
    assert_eq!(names(&s), ["macro"]);
    let (p, _d) = write_slide("store", &bytes);
    let local = self::engine().open(&p).unwrap();
    let r = crate::ReadRequest::at_level(0, -3, 2, 40, 33);
    assert_eq!(
        s.read(r).unwrap().as_bytes(),
        local.read(r).unwrap().as_bytes()
    );
    let m = s.read_associated("macro").unwrap();
    assert_eq!((m.width(), m.height()), (24, 16));
}

/// The recorded view of the same slide: levels, properties, the macro image, and windows
/// across the seams of each level.
fn same_as_recorded(s: &Slide, p: &std::path::Path) {
    golden_summary!("trestle", p);
    let gold = golden!("trestle", p).unwrap();
    assert_eq!(s.properties(), gold.properties());
    let gold_levels: Vec<(u64, u64, f64, u32, u32)> = gold
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
        .collect();
    let levels: Vec<(u64, u64, f64, u32, u32)> = s
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
        .collect();
    assert_eq!(levels, gold_levels);
    assert_eq!(names(s), gold.associated_images());
    for (i, l) in s.levels().iter().enumerate() {
        // a window over the seams near the middle, and the bottom-right corner
        let (tw, th) = (i64::from(l.tile_width), i64::from(l.tile_height));
        let (cx, cy) = (l.width as i64 / 2 / tw * tw, l.height as i64 / 2 / th * th);
        for (x, y, w, h) in [
            (cx - 37, cy - 21, 600, 400),
            (l.width as i64 - 300, l.height as i64 - 200, 320, 230),
        ] {
            let got = s.read(crate::ReadRequest::at_level(i, x, y, w, h)).unwrap();
            let want = gold.read_region(i, x, y, w, h).unwrap();
            assert_eq!(got.as_bytes(), &want.data[..], "level {i} at {x},{y}");
        }
    }
    let m = s.read_associated("macro").unwrap();
    let om = gold.read_associated_image("macro").unwrap();
    assert_eq!((m.width(), m.height()), (om.width, om.height));
    assert_eq!(m.as_bytes(), &om.data[..]);
}

/// OpenSlide test data Trestle/CMU-1: tiles overlap on the first three
/// levels (sizes without the overlaps, as OpenSlide), the macro image is the `.Full` JPEG
/// beside the file.
#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn trestle_cmu1() {
    let p = slide("trestle/CMU-1/CMU-1.tif");
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "trestle");
    assert_eq!(
        sizes(&s),
        [
            (40000, 27712),
            (20000, 13856),
            (10000, 6928),
            (4992, 3456),
            (2496, 1728),
            (1248, 864),
            (624, 432),
        ]
    );
    let mpp = s.info().mpp.unwrap();
    assert!((mpp.0 - 0.574691891670227).abs() < 1e-6, "{mpp:?}");
    let prop = |k: &str| s.properties().get(k).map(String::as_str);
    assert_eq!(prop("openslide.vendor"), Some("trestle"));
    assert_eq!(prop("openslide.objective-power"), Some("10"));
    assert_eq!(prop("openslide.background-color"), Some("E6E6E6"));
    assert_eq!(prop("trestle.OverlapsXY"), Some("64 64 32 32 16 16"));
    assert_eq!(prop("tiff.Software"), Some("MedScan v3.4.2.1 - Release"));
    assert_eq!(names(&s), ["macro"]);
    let m = s.read_associated("macro").unwrap();
    assert_eq!((m.width(), m.height()), (2688, 1248));
    same_as_recorded(&s, &p);
}

/// OpenSlide test data Trestle/CMU-3.
#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn trestle_cmu3() {
    let p = slide("trestle/CMU-3/CMU-3.tif");
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "trestle");
    assert_eq!(
        sizes(&s)[..4],
        [(56896, 38080), (28448, 19040), (14224, 9520), (7104, 4752)]
    );
    same_as_recorded(&s, &p);
}

/// CMU-1 and its macro from a store
/// read as the file does.
#[cfg(feature = "object-store")]
#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn sample_from_a_store_reads_like_the_file() {
    use std::sync::Arc;

    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    use crate::core::task::block_on;

    let p = slide("trestle/CMU-1/CMU-1.tif");
    let mem = Arc::new(InMemory::new());
    for name in ["CMU-1.tif", "CMU-1.Full"] {
        let b = std::fs::read(p.with_file_name(name)).unwrap();
        block_on(mem.put(&ObjPath::from(name), b.into())).unwrap();
    }
    let engine = engine();
    let store: Arc<dyn ObjectStore> = mem;
    engine.remotes().with_client("mem://cmu1", store).unwrap();
    let b = engine
        .open(crate::Location::Url("mem://cmu1/CMU-1.tif".into()))
        .unwrap();
    let a = engine.open(&p).unwrap();
    assert_eq!(a.levels(), b.levels());
    assert_eq!(a.properties(), b.properties());
    assert_eq!(names(&b), ["macro"]);
    assert_eq!(
        a.read_associated("macro").unwrap().as_bytes(),
        b.read_associated("macro").unwrap().as_bytes()
    );
    // across the seams of level 0 (every 384 x 288 pixels, from 64 x 64 overlaps)
    let r = crate::ReadRequest::at_level(0, 19900, 13700, 600, 400);
    assert!(a.read(r).unwrap().as_bytes() == b.read(r).unwrap().as_bytes());
}
