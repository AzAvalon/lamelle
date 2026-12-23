//! The BIF driver: the BIF cases of the TIFF vendors and damaged files; stitched slides
//! written here (areas, joints, overlapping tiles, levels packing several level-0 tiles in a
//! tile) against the golden tables; hostile stitching; the OpenSlide samples of
//! this machine.

use lamelle_testkit::{
    slides::{Dir, TempDir, slide, tiff_dirs},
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

fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

const BIF_XMP: &str = r#"<iScan Magnification="20" ScanRes="0.465"/>"#;

fn ascii(tag: u16, s: &str) -> Ent {
    W::classic().ascii(tag, s)
}

fn open_ok(name: &str, bytes: &[u8]) -> (Slide, TempDir) {
    let (p, dir) = write(name, bytes);
    let s = engine().open(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
    (s, dir)
}

fn open_err(bytes: &[u8]) -> Error {
    let (p, _dir) = write("e.bif", bytes);
    match engine().open(&p) {
        Ok(s) => panic!("opened as {}", s.info().flavor),
        Err(e) => e,
    }
}

fn sizes(s: &Slide) -> Vec<(u64, u64)> {
    s.levels().iter().map(|l| (l.width, l.height)).collect()
}

fn names(s: &Slide) -> Vec<&str> {
    s.associated().iter().map(|a| a.name.as_str()).collect()
}

/// One uncompressed RGB strip of `width` x `height` pixels of the pattern, appended; its
/// entries.
fn stripped(w: &mut W, width: u32, height: u32) -> Vec<Ent> {
    let mut data = Vec::new();
    for y in 0..height {
        for x in 0..width {
            data.extend_from_slice(&px(x, y));
        }
    }
    let at = w.blob(&data);
    let mut e = w.rgb_tags(width, height);
    for t in [
        w.long(273, at as u32),
        w.long(279, data.len() as u32),
        w.long(278, height),
    ] {
        e = with(e, t);
    }
    e
}

/// A 64 x 48 level of 16-pixel tiles with `tags`, its 32 x 24 half, and the directories
/// `extra` adds.
fn two_levels(tags: Vec<Ent>, extra: impl FnOnce(&mut W) -> Vec<Vec<Ent>>) -> Vec<u8> {
    let mut w = W::classic();
    let mut e0 = w.rgb_tiled(64, 48, 16, px);
    for t in tags {
        e0 = with(e0, t);
    }
    let e1 = with(
        w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y)),
        w.ascii(270, "level=1 mag=10 quality=90"),
    );
    let more = extra(&mut w);
    let mut dirs = vec![w.ifd(&e0), w.ifd(&e1)];
    for e in more {
        dirs.push(w.ifd(&e));
    }
    w.chain(&dirs);
    w.finish()
}

/// Every pixel of a window of `level` as recorded.
fn same_as_recorded(
    s: &Slide,
    p: &std::path::Path,
    level: usize,
    (x, y, w, h): (i64, i64, u32, u32),
) {
    golden_summary!("bif", p);
    let gold = golden!("bif", p).unwrap();
    let got = s
        .read(crate::ReadRequest::at_level(level, x, y, w, h))
        .unwrap();
    let want = gold.read_region(level, x, y, w, h).unwrap();
    assert_eq!(got.as_bytes(), &want.data[..], "level {level} at {x},{y}");
}

/// `tests/tiff_vendors.rs`: a BIF whose thumbnail or label cannot be read opens without it,
/// its levels readable.
#[rstest]
#[case::thumbnail("Thumbnail")]
#[case::label("Label Image")]
#[case::label_underscore("Label_Image")]
fn unreadable_associated_image_is_left_out(#[case] name: &str) {
    let bytes = two_levels(
        vec![ascii(270, "level=0 mag=20 quality=90"), ascii(700, BIF_XMP)],
        |w| {
            vec![with(
                with(stripped(w, 16, 12), w.short(259, 99)),
                w.ascii(270, name),
            )]
        },
    );
    let (s, dir) = open_ok("assoc.bif", &bytes);
    assert_eq!(s.info().flavor, "ventana");
    assert_eq!(s.info().vendor, Some(Vendor::Ventana));
    assert!(s.associated().is_empty());
    same_as_recorded(&s, &dir.0.join("assoc.bif"), 0, (0, 0, 64, 48));
}

/// The same directories readable: listed under OpenSlide's names.
#[rstest]
#[case::thumbnail("Thumbnail", "thumbnail")]
#[case::label("Label Image", "macro")]
#[case::label_underscore("Label_Image", "macro")]
fn associated_images(#[case] desc: &str, #[case] name: &str) {
    let bytes = two_levels(
        vec![ascii(270, "level=0 mag=20 quality=90"), ascii(700, BIF_XMP)],
        |w| vec![with(stripped(w, 16, 12), w.ascii(270, desc))],
    );
    let (s, _dir) = open_ok("assoc.bif", &bytes);
    assert_eq!(names(&s), [name]);
    let a = s.read_associated(name).unwrap();
    assert_eq!((a.width(), a.height()), (16, 12));
    assert_eq!(&a.as_bytes()[(11 * 16 + 15) * 3..][..3], &px(15, 11));
}

/// A read of an associated image's directory failing (the storage: it may read next time)
/// fails the open; it is not taken for a damaged image, left out.
/// Each awaited step of the open fails in turn: every open either fails or has the
/// thumbnail.
#[test]
fn a_storage_fault_on_an_associated_image_fails_the_open() {
    use crate::formats::restart_damage::{faults_leave_nothing_out, open_each_step_failing};
    let bytes = two_levels(
        vec![ascii(270, "level=0 mag=20 quality=90"), ascii(700, BIF_XMP)],
        |w| vec![with(stripped(w, 16, 12), w.ascii(270, "Thumbnail"))],
    );
    faults_leave_nothing_out("assoc.bif", bytes.clone());
    let opens = open_each_step_failing(&[("assoc.bif", bytes)], "assoc.bif");
    assert!(opens.len() > 3, "{} steps", opens.len());
    for (k, r) in opens.iter().enumerate() {
        match r {
            Ok(s) => {
                assert_eq!(s.info().flavor, "ventana", "step {k}");
                assert_eq!(names(s), ["thumbnail"], "step {k}");
            }
            Err(e) => assert_eq!(e.kind(), ErrorKind::Retryable, "step {k}: {e}"),
        }
    }
}

/// A magnification of 0 or below is no objective power; the properties keep it.
#[rstest]
#[case::zero("0")]
#[case::negative("-1")]
fn a_magnification_that_is_not_positive_is_no_objective_power(#[case] mag: &str) {
    let xmp = BIF_XMP.replace("Magnification=\"20\"", &format!("Magnification=\"{mag}\""));
    let bytes = two_levels(
        vec![ascii(270, "level=0 mag=20 quality=90"), ascii(700, &xmp)],
        |_| vec![],
    );
    let (s, _dir) = open_ok("mag.bif", &bytes);
    assert_eq!(s.properties()["openslide.objective-power"], mag);
    assert_eq!(s.info().objective_power, None);
}

/// `tests/tiff_vendors.rs`: level descriptions whose magnification gives no usable downsample,
/// or that have none, are refused.
#[rstest]
#[case::zero_mag("level=1 mag=0 quality=90", "BIF: magnification 0 for level 0 at 20")]
#[case::nan_mag(
    "level=1 mag=NaN quality=90",
    "BIF: magnification NaN for level 0 at 20"
)]
#[case::larger_mag("level=1 mag=40 quality=90", "BIF: magnification 40 for level 0 at 20")]
#[case::no_mag("level=1 quality=90", "BIF: level description")]
#[case::bad_level("level=x mag=10", "BIF: level description")]
fn bad_level_descriptions_are_refused(#[case] desc: &str, #[case] want: &str) {
    let mut w = W::classic();
    let e0 = with(
        with(
            w.rgb_tiled(64, 48, 16, px),
            w.ascii(270, "level=0 mag=20 quality=90"),
        ),
        w.ascii(700, BIF_XMP),
    );
    let e1 = with(
        w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y)),
        w.ascii(270, desc),
    );
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    let e = open_err(&w.finish());
    assert!(
        matches!(&e, Error::Corrupt(_)) && e.to_string().contains(want),
        "{e}"
    );
}

/// `tests/tiff_vendors.rs`: properties from the iScan element; levels from their descriptions
/// in any directory order; without stitching data, plain grids.
#[test]
fn levels_in_any_directory_order() {
    let mut w = W::classic();
    let e1 = with(
        with(
            w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y)),
            w.ascii(270, "level=1 mag=10 quality=90"),
        ),
        w.ascii(700, BIF_XMP),
    );
    let e0 = with(
        w.rgb_tiled(64, 48, 16, px),
        w.ascii(270, "level=0 mag=20 quality=90"),
    );
    let d = [w.ifd(&e1), w.ifd(&e0)];
    w.chain(&d);
    let (s, dir) = open_ok("order.bif", &w.finish());
    assert_eq!(s.info().flavor, "ventana");
    assert_eq!(sizes(&s), [(64, 48), (32, 24)]);
    let img = s
        .read(crate::ReadRequest::at_level(1, 0, 0, 32, 24))
        .unwrap();
    for (i, got) in img.as_bytes().chunks(3).enumerate() {
        let (x, y) = (i as u32 % 32, i as u32 / 32);
        assert_eq!(got, px(2 * x, 2 * y), "pixel {x},{y}");
    }
    assert_eq!(s.properties()["ventana.ScanRes"], "0.465");
    assert_eq!(s.info().mpp, Some((0.465, 0.465)));
    assert_eq!(s.properties()["openslide.objective-power"], "20");
    golden_summary!("bif", dir.0.join("order.bif"));
    let gold = golden!("bif", dir.0.join("order.bif")).unwrap();
    assert_eq!(s.properties(), gold.properties());
}

/// A tile of a stitched level: pixel (x, y) of level-0 tile (c, r) holds (x, y, the tile's
/// number); the levels below pack 2 x 2 (4 x 4) level-0 tiles in one tile of theirs, each
/// sampled every 2 (4) pixels.
fn bif_tile_px(spt: u32) -> impl Fn(u32, u32) -> [u8; 3] {
    move |x, y| {
        let t = 16 / spt;
        let (c, r) = (x / t, y / t);
        let (lx, ly) = ((x % t) * spt, (y % t) * spt);
        [lx as u8, ly as u8, (r * 16 + c) as u8 + 1]
    }
}

/// `<EncodeInfo>` of `areas` (`ImageInfo` attributes and joints) and their origins.
fn encode_info(areas: &[(&str, &str)], origins: &[&str]) -> String {
    let infos: String = areas
        .iter()
        .map(|(a, joints)| format!("<ImageInfo {a}>{joints}</ImageInfo>"))
        .collect();
    let origins: String = origins
        .iter()
        .enumerate()
        .map(|(i, o)| format!("<AOI{i} {o}/>"))
        .collect();
    format!(
        "<EncodeInfo Ver=\"2\"><SlideStitchInfo>{infos}</SlideStitchInfo>\
         <AoiOrigin>{origins}</AoiOrigin></EncodeInfo>"
    )
}

fn joint(dir: &str, t1: u32, t2: u32, ox: i32, oy: i32, confidence: i32) -> String {
    format!(
        "<TileJointInfo Tile1=\"{t1}\" Tile2=\"{t2}\" Direction=\"{dir}\" \
         OverlapX=\"{ox}\" OverlapY=\"{oy}\" Confidence=\"{confidence}\"/>"
    )
}

/// A stitched BIF of 16-pixel tiles: level 0 a grid of `cols` x `rows` tiles holding the areas
/// of `encode`, then the 1/2 and 1/4 levels packing 2 x 2 and 4 x 4 level-0 tiles a tile; a
/// thumbnail.
fn stitched(cols: u32, rows: u32, encode: &str) -> Vec<u8> {
    stitched_levels(cols, rows, encode, &[(20, 8, 16), (10, 4, 16)])
}

/// A stitched BIF as [`stitched`], its levels below level 0 (magnification 40) given as
/// (magnification, pixels a level-0 tile takes on the level per axis, TIFF tile side).
fn stitched_levels(cols: u32, rows: u32, encode: &str, below: &[(u32, u32, u32)]) -> Vec<u8> {
    let mut w = W::classic();
    let e0 = [
        w.ascii(270, "level=0 mag=40 quality=95"),
        w.ascii(700, encode),
    ]
    .into_iter()
    .fold(w.rgb_tiled(16 * cols, 16 * rows, 16, bif_tile_px(1)), with);
    let mut levels = vec![e0];
    for (n, &(mag, side, tile)) in below.iter().enumerate() {
        levels.push(with(
            w.rgb_tiled(side * cols, side * rows, tile, bif_tile_px(16 / side)),
            w.ascii(270, &format!("level={} mag={mag} quality=95", n + 1)),
        ));
    }
    let thumb = [
        w.ascii(270, "Thumbnail"),
        w.ascii(700, &format!("<root>{BIF_XMP}</root>")),
    ]
    .into_iter()
    .fold(stripped(&mut w, 8, 6), with);
    let mut d = vec![w.ifd(&thumb)];
    for e in &levels {
        d.push(w.ifd(e));
    }
    w.chain(&d);
    w.finish()
}

/// Every level of `bytes`, whole and past its edges, against the golden tables; and its data
/// regions.
fn every_level_as_recorded(name: &str, bytes: &[u8]) {
    let (s, dir) = open_ok(name, bytes);
    let p = dir.0.join(name);
    golden_summary!("bif", &p);
    let gold = golden!("bif", &p).unwrap();
    let gold_sizes: Vec<_> = gold.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(sizes(&s), gold_sizes);
    for (level, l) in s.levels().iter().enumerate() {
        let (w, h) = (l.width as u32, l.height as u32);
        same_as_recorded(&s, &p, level, (-2, -2, w + 4, h + 4));
        let regions: Vec<_> = s
            .data_regions(level)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        let want: Vec<_> = gold
            .data_regions(level)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        assert_eq!(regions, want, "level {level}");
    }
}

/// One area of 4 x 3 tiles: joints of their own (overlaps of 2 to 5 pixels, offsets across of
/// up to 2), one of no confidence, a missing one; every level against the golden tables, cells
/// across the seams; regions and properties.
#[test]
fn tiles_overlap_where_their_joints_put_them() {
    let joints = [
        // bottom row (tiles 1 2 3 4, left to right)
        joint("RIGHT", 1, 2, 3, 1, 90),
        joint("RIGHT", 2, 3, 2, 0, 80),
        joint("RIGHT", 3, 4, 5, -2, 70),
        // middle row (tiles 8 7 6 5, right to left)
        joint("RIGHT", 8, 7, 4, 0, 60),
        joint("RIGHT", 7, 6, 3, 1, 0),
        // top row (9 10 11 12)
        joint("RIGHT", 9, 10, 2, 0, 50),
        joint("RIGHT", 10, 11, 4, 1, 50),
        joint("RIGHT", 11, 12, 3, 0, 50),
        // up joints: tile 8 above 1, 7 above 2, 9 above 8, 10 above 7
        joint("UP", 1, 8, 1, 3, 90),
        joint("UP", 2, 7, -1, 4, 20),
        joint("UP", 8, 9, 0, 2, 70),
        joint("UP", 7, 10, 2, 5, 10),
    ]
    .concat();
    let encode = encode_info(
        &[(
            "NumCols=\"4\" NumRows=\"3\" Pos-X=\"7\" Pos-Y=\"100\"",
            &joints,
        )],
        &["OriginX=\"0\" OriginY=\"0\""],
    );
    let bytes = stitched(4, 4, &encode);
    let (s, dir) = open_ok("s.bif", &bytes);
    let p = dir.0.join("s.bif");
    assert_eq!(s.info().flavor, "ventana");
    golden_summary!("bif", &p);
    let gold = golden!("bif", &p).unwrap();
    assert_eq!(s.properties(), gold.properties());
    let levels: Vec<(u64, u64, f64, u32, u32)> = s
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
        .collect();
    let gold_levels: Vec<(u64, u64, f64, u32, u32)> = gold
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
        .collect();
    assert_eq!(levels, gold_levels);
    for (level, l) in s.levels().iter().enumerate() {
        let (w, h) = (l.width as u32, l.height as u32);
        for window in [
            (0, 0, w, h),
            (-5, -3, w + 10, h + 7),
            (11, 9, 9, 13),
            (i64::from(w) / 2, i64::from(h) / 2, 3, 3),
        ] {
            same_as_recorded(&s, &p, level, window);
        }
        let regions: Vec<_> = s
            .data_regions(level)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        let want: Vec<_> = gold
            .data_regions(level)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        assert_eq!(regions, want, "level {level}");
    }
    assert_eq!(names(&s), ["thumbnail"]);
    // properties from the first directory's XMP (the thumbnail's): an iScan below the root
    assert_eq!(s.properties()["ventana.Magnification"], "20");
    assert_eq!(s.info().objective_power, Some(20.0));
}

/// Two areas: stage Y up, the higher one first; areas placed apart on the level, the space
/// between them background; against the golden tables.
#[test]
fn two_areas_are_placed_apart() {
    let a = [joint("RIGHT", 1, 2, 2, 0, 50), joint("UP", 1, 4, 0, 3, 50)].concat();
    let b = joint("RIGHT", 1, 2, 4, 1, 50);
    let encode = encode_info(
        &[
            ("NumCols=\"2\" NumRows=\"2\" Pos-X=\"0\" Pos-Y=\"40\"", &a),
            ("NumCols=\"2\" NumRows=\"1\" Pos-X=\"50\" Pos-Y=\"0\"", &b),
        ],
        &[
            "OriginX=\"0\" OriginY=\"0\"",
            "OriginX=\"32\" OriginY=\"32\"",
        ],
    );
    let bytes = stitched(4, 4, &encode);
    let (s, dir) = open_ok("two.bif", &bytes);
    let p = dir.0.join("two.bif");
    golden_summary!("bif", &p);
    let gold = golden!("bif", &p).unwrap();
    assert_eq!(s.properties(), gold.properties());
    assert_eq!(s.data_regions(0).unwrap().len(), 2);
    for (level, l) in s.levels().iter().enumerate() {
        let (w, h) = (l.width as u32, l.height as u32);
        same_as_recorded(&s, &p, level, (-2, -2, w + 4, h + 4));
    }
}

/// The items of the levels and their spatial indices count against `tile_table_bytes`: each
/// level holds every level-0 tile of every area; a budget of the items alone refuses the slide.
#[test]
fn placed_items_are_bounded_by_the_table_limit() {
    use crate::formats::placed::{ITEM_BYTES, index_roof};
    let encode = encode_info(
        &[("NumCols=\"4\" NumRows=\"3\" Pos-X=\"0\" Pos-Y=\"0\"", "")],
        &["OriginX=\"0\" OriginY=\"0\""],
    );
    let (p, _dir) = write("items.bif", &stitched(4, 4, &encode));
    let at = |n: u64| Limits {
        tile_table_bytes: ByteSize::bytes(n * ITEM_BYTES),
        ..Limits::DEFAULT
    };
    let open = |l: Limits| Engine::builder().limits(l).build().unwrap().open(&p);
    // 12 tiles at each of 3 levels
    for n in [35, 36] {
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
    let mut room = at(36);
    room.tile_table_bytes = ByteSize::bytes(room.tile_table_bytes.as_bytes() + index_roof(36, 3));
    assert!(open(room).is_ok());
}

/// Stitching data refused at open: what the stitching parser refuses, and levels the
/// arithmetic would make larger than a TIFF image or empty.
#[rstest]
#[case::down_joint(
    encode_info(&[("NumCols=\"1\" NumRows=\"2\" Pos-X=\"0\" Pos-Y=\"0\"", &joint("DOWN", 1, 2, 0, 3, 1))], &["OriginX=\"0\" OriginY=\"0\""]),
    ErrorKind::Unsupported,
    "joint direction"
)]
#[case::far_position(
    encode_info(&[("NumCols=\"1\" NumRows=\"1\" Pos-X=\"1e300\" Pos-Y=\"0\"", "")], &["OriginX=\"0\" OriginY=\"0\""]),
    ErrorKind::BadInput,
    "a level of 9223372036854776000 pixels"
)]
#[case::areas_of_too_many_tiles(
    encode_info(&[("NumCols=\"1048576\" NumRows=\"5\" Pos-X=\"0\" Pos-Y=\"0\"", "")], &["OriginX=\"0\" OriginY=\"0\""]),
    ErrorKind::BadInput,
    "areas of more than"
)]
fn hostile_stitching_is_refused(
    #[case] encode: String,
    #[case] kind: ErrorKind,
    #[case] want: &str,
) {
    let e = open_err(&stitched(4, 4, &encode));
    assert_eq!(e.kind(), kind, "{e}");
    assert!(e.to_string().contains(want), "{e}");
}

/// An area whose origin is far past the level's grid places tiles that are in no TIFF tile:
/// they paint nothing.
#[test]
fn tiles_outside_the_grid_paint_nothing() {
    let encode = encode_info(
        &[("NumCols=\"2\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"", "")],
        &["OriginX=\"48\" OriginY=\"0\""],
    );
    let (s, dir) = open_ok("out.bif", &stitched(4, 1, &encode));
    let p = dir.0.join("out.bif");
    for (level, l) in s.levels().iter().enumerate() {
        same_as_recorded(&s, &p, level, (0, 0, l.width as u32, l.height as u32));
    }
}

/// Two areas over the same place, the one lower on the tile grid listed first: where tiles
/// overlap, the tile of the higher row (then column) shows, whatever the areas' order, as
/// OpenSlide paints. Painted in area order, the second area's tiles
/// would show.
#[test]
fn overlapping_areas_paint_by_row_then_column() {
    let encode = encode_info(
        &[
            ("NumCols=\"2\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"", ""),
            ("NumCols=\"2\" NumRows=\"1\" Pos-X=\"5\" Pos-Y=\"3\"", ""),
        ],
        &[
            "OriginX=\"0\" OriginY=\"32\"",
            "OriginX=\"0\" OriginY=\"0\"",
        ],
    );
    every_level_as_recorded("overlap.bif", &stitched(4, 4, &encode));
}

/// An area past the grid's right edge, over two rows: its tiles past the edge are in no TIFF
/// tile and paint nothing. Without the check, column 4 of a 4-column grid would read the first
/// tile of the next row.
#[test]
fn tiles_past_the_right_edge_paint_nothing_on_any_row() {
    let encode = encode_info(
        &[("NumCols=\"2\" NumRows=\"2\" Pos-X=\"0\" Pos-Y=\"0\"", "")],
        &["OriginX=\"48\" OriginY=\"0\""],
    );
    every_level_as_recorded("edge.bif", &stitched(4, 2, &encode));
}

/// A level whose TIFF tiles are smaller than the level-0 tiles it packs (8 pixels where 2 x 2
/// level-0 tiles take 16): a sub-tile is cut at the TIFF tile's edge, and one left with nothing
/// is no item. A read clips a paint to its decoded chunk
/// anyway, so the pixels would not tell: every item's source is checked to lie in its tile.
#[test]
fn sub_tiles_are_cut_at_a_smaller_level_tile() {
    use crate::core::source::Layout;
    let joints = [
        joint("RIGHT", 1, 2, 3, 1, 90),
        joint("RIGHT", 2, 3, 2, 0, 80),
    ]
    .concat();
    let encode = encode_info(
        &[(
            "NumCols=\"4\" NumRows=\"2\" Pos-X=\"7\" Pos-Y=\"100\"",
            &joints,
        )],
        &["OriginX=\"0\" OriginY=\"0\""],
    );
    let bytes = stitched_levels(4, 4, &encode, &[(20, 8, 8), (10, 4, 16)]);
    every_level_as_recorded("small.bif", &bytes);
    let (s, _dir) = open_ok("small.bif", &bytes);
    for (level, tile) in [(0, 16), (1, 8), (2, 16)] {
        let Layout::Placed { items, .. } = &s.state().desc.images[0].levels[level].layout else {
            panic!("level {level} not placed");
        };
        assert!(!items.is_empty());
        for it in items.iter() {
            assert!(
                it.src.x + i64::from(it.dst.w) <= tile && it.src.y + i64::from(it.dst.h) <= tile,
                "level {level}: {it:?}"
            );
        }
    }
}

/// Levels at downsamples that are not whole (40 / 15 and 40 / 6): each TIFF tile packs the
/// whole part of the downsample (2 and 6) level-0 tiles per axis; also with an area
/// past the grid's right edge.
#[rstest]
#[case::joints(
    encode_info(
        &[("NumCols=\"4\" NumRows=\"3\" Pos-X=\"7\" Pos-Y=\"100\"", &[joint("RIGHT", 1, 2, 3, 1, 90), joint("UP", 1, 8, 1, 3, 90)].concat())],
        &["OriginX=\"0\" OriginY=\"0\""],
    ),
    4
)]
#[case::past_the_edge(
    encode_info(
        &[
            ("NumCols=\"3\" NumRows=\"2\" Pos-X=\"0\" Pos-Y=\"40\"", ""),
            ("NumCols=\"3\" NumRows=\"3\" Pos-X=\"9\" Pos-Y=\"0\"", ""),
        ],
        &["OriginX=\"16\" OriginY=\"0\"", "OriginX=\"48\" OriginY=\"32\""],
    ),
    5
)]
fn levels_at_downsamples_that_are_not_whole(#[case] encode: String, #[case] cols: u32) {
    every_level_as_recorded(
        "frac.bif",
        &stitched_levels(cols, 5, &encode, &[(15, 6, 16), (6, 2, 16)]),
    );
}

/// `tests/robustness.rs`: a level-0 EncodeInfo nested too deep fails the open; an iScan nested
/// too deep in the first directory gives no `ventana.*` property.
#[test]
fn deep_xml() {
    let deep = |root: &str| format!("<{root}>{}{}</x>", "<a>".repeat(100), "</a>".repeat(100));
    let encode = deep("EncodeInfo Ver=\"2\" iScan=\"\"");
    let mut level = Dir::rgb(32, 24, 16, 1);
    level.desc = Some("level=0 mag=20 quality=90".into());
    level.ascii = vec![(700, encode.replace("</x>", "</EncodeInfo>"))];
    let (p, _dir) = write("b.bif", &tiff_dirs(&[level]));
    let e = engine().open(&p).err().unwrap();
    assert!(e.to_string().contains("nested deeper"), "{e}");
    let mut thumb = Dir::rgb(16, 16, 16, 2);
    thumb.desc = Some("Thumbnail".into());
    thumb.ascii = vec![(700, deep("iScan Mode=\"x\"").replace("</x>", "</iScan>"))];
    let mut level = Dir::rgb(32, 24, 16, 1);
    level.desc = Some("level=0 mag=20 quality=90".into());
    let (s, _dir) = open_ok("t.bif", &tiff_dirs(&[thumb, level]));
    assert_eq!(s.info().flavor, "ventana");
    assert!(!s.properties().keys().any(|k| k.starts_with("ventana.")));
}

/// Damaged anywhere in its head, a stitched BIF fails cleanly; each awaited step of its open
/// failing in turn too.
#[test]
fn damaged_bif_fails_cleanly() {
    use crate::formats::restart_damage::{fail_each_step, run};
    let encode = encode_info(
        &[(
            "NumCols=\"2\" NumRows=\"2\" Pos-X=\"3\" Pos-Y=\"0\"",
            &[joint("RIGHT", 1, 2, 2, 0, 50), joint("UP", 1, 4, 0, 3, 50)].concat(),
        )],
        &["OriginX=\"0\" OriginY=\"0\""],
    );
    let bytes = stitched(2, 2, &encode);
    run(
        &[("s.bif", bytes.clone())],
        "s.bif",
        bytes.len(),
        800,
        0xb1f0_5eed,
    );
    assert!(fail_each_step(&[("s.bif", bytes)], "s.bif") > 0);
}

/// OpenSlide test data OS-2.bif (`fmt/bif0.bif`, iScan, RIGHT joints) and
/// Ventana-1.bif (`fmt/bif-dp200.bif`, DP 200, LEFT joints): levels, properties, regions and
/// the associated images as recorded; windows across seams of each level.
#[rstest]
#[case::iscan("fmt/bif0.bif", &[(115055, 76369), (57528, 38185), (28764, 19093)], (70000, 40000))]
#[case::dp200(
    "fmt/bif-dp200.bif",
    &[(23432, 21504), (11716, 10752), (5858, 5376), (2929, 2688)],
    (10000, 10000)
)]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn samples_read_as_recorded(
    #[case] rel: &str,
    #[case] first: &[(u64, u64)],
    #[case] tissue: (i64, i64),
) {
    let p = slide(rel);
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "ventana");
    assert_eq!(&sizes(&s)[..first.len()], first);
    let gold = golden!("bif", &p).unwrap();
    assert_eq!(s.properties(), gold.properties());
    let levels: Vec<(u64, u64, f64, u32, u32)> = s
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
        .collect();
    let gold_levels: Vec<(u64, u64, f64, u32, u32)> = gold
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
        .collect();
    assert_eq!(levels, gold_levels);
    assert_eq!(names(&s), gold.associated_images());
    for (i, l) in s.levels().iter().enumerate() {
        let regions: Vec<_> = s
            .data_regions(i)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        let want: Vec<_> = gold
            .data_regions(i)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        assert_eq!(regions, want, "level {i}");
        let d = l.downsample;
        let (tx, ty) = ((tissue.0 as f64 / d) as i64, (tissue.1 as f64 / d) as i64);
        for (x, y, w, h) in [
            (tx, ty, 1500, 1100),
            (-20, -20, 600, 400),
            (l.width as i64 - 300, l.height as i64 - 200, 400, 300),
        ] {
            let got = s.read(crate::ReadRequest::at_level(i, x, y, w, h)).unwrap();
            let want = gold.read_region(i, x, y, w, h).unwrap();
            assert!(
                got.as_bytes() == &want.data[..],
                "{rel} level {i} at {x},{y}"
            );
        }
    }
    for n in gold.associated_images() {
        let m = s.read_associated(n).unwrap();
        let om = gold.read_associated_image(n).unwrap();
        assert_eq!((m.width(), m.height()), (om.width, om.height));
        assert!(m.as_bytes() == &om.data[..], "{n}");
    }
}

/// The BIF fuzz seed: two levels, the second first, with the iScan XMP.
#[cfg(feature = "fuzzing")]
#[test]
#[ignore = "writes the fuzz seeds: LAMELLE_FUZZ_SEEDS=<dir>"]
fn write_fuzz_seed() {
    let bytes = two_levels(
        vec![ascii(270, "level=0 mag=20 quality=90"), ascii(700, BIF_XMP)],
        |_| Vec::new(),
    );
    crate::fuzzing::write_fuzz_seed("bif", "two-levels.bif", &bytes);
}
