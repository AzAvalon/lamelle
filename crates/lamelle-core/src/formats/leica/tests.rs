//! The Leica driver: a slide written here, damaged and fuzzed Leica files, synthetic collections of
//! several main images against the golden tables, hostile collections; the OpenSlide sample of this
//! machine.

use lamelle_testkit::{
    slides::{slide, tiled_tiff_strings},
    tiff::{Ent, W, with, write},
};
use rstest::rstest;

use crate::{
    ByteSize,
    api::Engine,
    core::{
        error::{Error, ErrorKind, Limit},
        geom::Region,
        limits::Limits,
        source::Vendor,
    },
    formats::{
        opened::{open_err, open_ok, sizes},
        tiff::testutil::{ICC, two_tile_file},
    },
    test_support::engine,
};

const NS: &str = "http://www.leica-microsystems.com/scn/2010/10/01";

/// One image of a collection: its view (offset and size, nm), its illumination, objective and
/// dimensions (directory, width, height, z).
struct Img<'a> {
    view: (i64, i64, i64, i64),
    light: &'a str,
    objective: &'a str,
    dims: Vec<(i64, i64, i64, u32)>,
}

impl Img<'_> {
    fn xml(&self) -> String {
        let (ox, oy, w, h) = self.view;
        let dims: String = self
            .dims
            .iter()
            .map(|&(ifd, dw, dh, z)| {
                format!(
                    "<dimension sizeX=\"{dw}\" sizeY=\"{dh}\" r=\"0\" z=\"{z}\" ifd=\"{ifd}\"/>"
                )
            })
            .collect();
        format!(
            "<image><creationDate>2010-10-29T10:37:44.03Z</creationDate>\
             <device model=\"Leica SCN400;Leica SCN\" version=\"1.4.0.10563 2010/09/08\"/>\
             <pixels>{dims}</pixels>\
             <view sizeX=\"{w}\" sizeY=\"{h}\" offsetX=\"{ox}\" offsetY=\"{oy}\"/>\
             <scanSettings><objectiveSettings><objective>{}</objective></objectiveSettings>\
             <illuminationSettings><numericalAperture>0.4</numericalAperture>\
             <illuminationSource>{}</illuminationSource></illuminationSettings></scanSettings>\
             </image>",
            self.objective, self.light
        )
    }
}

/// The XML of a collection of `w` x `h` nm holding `images`.
fn scn_xml(w: i64, h: i64, images: &[Img]) -> String {
    let images: String = images.iter().map(Img::xml).collect();
    format!(
        "<?xml version=\"1.0\"?><scn xmlns=\"{NS}\"><collection name=\"c\" sizeX=\"{w}\" \
         sizeY=\"{h}\"><barcode>MTIzNDU2</barcode>{images}</collection></scn>"
    )
}

fn bright<'a>(view: (i64, i64, i64, i64), dims: Vec<(i64, i64, i64, u32)>) -> Img<'a> {
    Img {
        view,
        light: "brightfield",
        objective: "20",
        dims,
    }
}

/// The pixel of a main image: its local position and its number.
fn area_px(n: u8) -> impl Fn(u32, u32) -> [u8; 3] {
    move |x, y| [x as u8, y as u8, n]
}

/// A collection of 64000 x 48000 nm: a macro of 64 x 48 pixels (directory 0, the XML's), main
/// image 1 at (4000, 2000) nm of 8000 x 6000 nm, main image 2 at (40000, 20000) of 4000 x 4000,
/// each of two levels (250 and 500 nm a pixel), its directories 1 and 2, then 3 and 4. `edit`
/// changes the images of the XML.
fn collection(edit: impl FnOnce(&mut Vec<Img>)) -> Vec<u8> {
    let mut images = vec![
        bright((0, 0, 64000, 48000), vec![(0, 64, 48, 0)]),
        bright(
            (4000, 2000, 8000, 6000),
            vec![(1, 32, 24, 0), (2, 16, 12, 0)],
        ),
        bright(
            (40000, 20000, 4000, 4000),
            vec![(3, 16, 16, 0), (4, 8, 8, 0)],
        ),
    ];
    edit(&mut images);
    let xml = scn_xml(64000, 48000, &images);
    let mut w = W::classic();
    let e0 = with(w.rgb_tiled(64, 48, 16, area_px(0)), w.ascii(270, &xml));
    let e1 = w.rgb_tiled(32, 24, 16, area_px(1));
    let e2 = w.rgb_tiled(16, 12, 16, area_px(11));
    let e3 = w.rgb_tiled(16, 16, 16, area_px(2));
    let e4 = w.rgb_tiled(8, 8, 16, area_px(22));
    let d: Vec<u64> = [e0, e1, e2, e3, e4].iter().map(|e| w.ifd(e)).collect();
    w.chain(&d);
    w.finish()
}

/// An objective of 0 or below is no objective power; the properties keep it.
#[rstest]
#[case::zero("0")]
#[case::negative("-1")]
fn an_objective_that_is_not_positive_is_no_objective_power(#[case] objective: &'static str) {
    let bytes = collection(|images| {
        for i in images {
            i.objective = objective;
        }
    });
    let (s, _dir) = open_ok("objective.scn", &bytes);
    assert_eq!(s.properties()["openslide.objective-power"], objective);
    assert_eq!(s.info().objective_power, None);
}

/// Main images placed on two shared levels, nothing between them; regions, properties, the
/// macro; every pixel as recorded.
#[test]
fn main_images_are_placed_on_shared_levels() {
    let bytes = collection(|_| {});
    let (s, dir) = open_ok("c.scn", &bytes);
    assert_eq!(s.info().flavor, "leica");
    assert_eq!(s.info().vendor, Some(Vendor::Leica));
    assert_eq!(sizes(&s), [(256, 192), (128, 96)]);
    assert_eq!(
        (s.levels()[0].tile_width, s.levels()[0].tile_height),
        (16, 16)
    );
    let r = |x, y, width, height| Region {
        x,
        y,
        width,
        height,
    };
    assert_eq!(
        s.data_regions(0).unwrap(),
        [r(16, 8, 32, 24), r(160, 80, 16, 16)]
    );
    assert_eq!(
        s.data_regions(1).unwrap(),
        [r(8, 4, 16, 12), r(80, 40, 8, 8)]
    );
    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "leica");
    assert_eq!(props["leica.barcode"], "123456");
    assert_eq!(props["openslide.objective-power"], "20");
    assert_eq!(props["openslide.bounds-x"], "16");
    assert_eq!(props["openslide.bounds-width"], "160");
    assert_eq!(props["openslide.region[1].y"], "80");
    golden_summary!("leica", dir.0.join("c.scn"));
    let gold = golden!("leica", dir.0.join("c.scn")).unwrap();
    assert_eq!(s.properties(), gold.properties());
    for (level, (w, h)) in [(0, (256u32, 192u32)), (1, (128, 96))] {
        for (x, y, rw, rh) in [(0, 0, w, h), (-7, 5, 40, 30), (150, 70, 40, 40)] {
            let got = s
                .read(crate::ReadRequest::at_level(level, x, y, rw, rh))
                .unwrap();
            let want = gold.read_region(level, x, y, rw, rh).unwrap();
            assert_eq!(got.as_bytes(), &want.data[..], "level {level} at {x},{y}");
        }
    }
    let img = s
        .read(crate::ReadRequest::at_level(0, 16, 8, 1, 1))
        .unwrap();
    assert_eq!(img.as_bytes(), [0, 0, 1]);
    let img = s
        .read(crate::ReadRequest::at_level(0, 175, 95, 1, 1))
        .unwrap();
    assert_eq!(img.as_bytes(), [15, 15, 2]);
    // between the areas: the background
    let img = s
        .read(crate::ReadRequest::at_level(0, 100, 50, 1, 1))
        .unwrap();
    assert_eq!(img.as_bytes(), [255; 3]);
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["macro"]);
    let m = s.read_associated("macro").unwrap();
    assert_eq!((m.width(), m.height()), (64, 48));
    assert_eq!(
        m.as_bytes(),
        &gold.read_associated_image("macro").unwrap().data[..]
    );
}

/// Two main images of the same directory at (0, 0) and
/// (20, 4), the absent tile of each as background, the regions, the macro, the ICC profile.
#[test]
fn areas_are_placed() {
    let images = [
        bright((0, 0, 40000, 12000), vec![(1, 2, 2, 0)]),
        bright((0, 0, 16000, 8000), vec![(0, 16, 8, 0)]),
        bright((20000, 4000, 16000, 8000), vec![(0, 16, 8, 0)]),
    ];
    let xml = scn_xml(40000, 12000, &images);
    let w = W::classic();
    let bytes = two_tile_file([5, 6, 7], vec![w.ascii(270, &xml)], vec![]);
    let (s, _dir) = open_ok("two.scn", &bytes);
    assert_eq!(sizes(&s), [(40, 12)]);
    let img = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 12))
        .unwrap();
    let px = |x: usize, y: usize| &img.as_bytes()[(y * 40 + x) * 3..][..3];
    assert_eq!(px(0, 0), [5, 6, 7]);
    assert_eq!(px(8, 0), [255; 3], "the absent tile");
    assert_eq!(px(19, 4), [255; 3]);
    assert_eq!(px(20, 4), [5, 6, 7]);
    assert_eq!(px(27, 11), [5, 6, 7]);
    assert_eq!(px(28, 11), [255; 3]);
    let regions = s.data_regions(0).unwrap();
    let r = |x, y| Region {
        x,
        y,
        width: 16,
        height: 8,
    };
    assert_eq!(regions, [r(0, 0), r(20, 4)]);
    assert_eq!(
        s.read_associated("macro").unwrap().as_bytes(),
        (1..=12u8).collect::<Vec<_>>()
    );
    assert!(matches!(
        s.read_associated("label"),
        Err(Error::NoAssociatedImage(_))
    ));
    let icc = s.icc_profile().unwrap().unwrap();
    assert_eq!(&icc[..], [ICC.as_bytes(), &[0]].concat());
}

/// A later main image paints over an earlier one where they overlap: the areas are painted
/// in collection order.
#[test]
fn a_later_main_image_paints_over_an_earlier_one() {
    let bytes = collection(|i| i[2].view = (8000, 4000, 4000, 4000));
    let (s, dir) = open_ok("over.scn", &bytes);
    golden_summary!("leica", dir.0.join("over.scn"));
    let gold = golden!("leica", dir.0.join("over.scn")).unwrap();
    let got = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 80, 60))
        .unwrap();
    let want = gold.read_region(0, 0, 0, 80, 60).unwrap();
    assert_eq!(got.as_bytes(), &want.data[..]);
    // area 2 at (32, 16) over area 1
    let img = s
        .read(crate::ReadRequest::at_level(0, 32, 16, 1, 1))
        .unwrap();
    assert_eq!(img.as_bytes(), [0, 0, 2]);
}

/// What is not a main image: z-planes other than 0, fluorescence, the macro; a slide of
/// fluorescence only has no main image.
#[test]
fn only_brightfield_z0_images_are_main_images() {
    let bytes = collection(|i| {
        i[1].dims.push((3, 16, 16, 1));
        i.push(Img {
            view: (0, 0, 1000, 1000),
            light: "fluorescence",
            objective: "40",
            dims: vec![(4, 8, 8, 0)],
        });
    });
    let (s, _dir) = open_ok("z.scn", &bytes);
    assert_eq!(s.data_regions(0).unwrap().len(), 2);
    let e = open_err(
        "e.scn",
        &collection(|i| {
            for im in i.iter_mut().skip(1) {
                im.light = "fluorescence";
            }
        }),
    );
    assert!(e.to_string().contains("SCN: no main image"), "{e}");
}

/// Collections refused, and hostile ones.
#[rstest]
#[case::dissimilar_objectives(|i: &mut Vec<Img>| i[2].objective = "40", "dissimilar main images")]
#[case::dissimilar_levels(|i: &mut Vec<Img>| { i[2].dims.pop(); }, "dissimilar main images")]
#[case::inconsistent_resolutions(|i: &mut Vec<Img>| i[2].view.2 = 8000, "inconsistent main image resolutions")]
#[case::no_dimension(|i: &mut Vec<Img>| i[1].dims.clear(), "image without dimensions")]
#[case::width_zero(|i: &mut Vec<Img>| i[1].dims[0].1 = 0, "dimension of width 0")]
#[case::negative_ifd(|i: &mut Vec<Img>| i[1].dims[0].0 = -1, "SCN: dimension of ifd -1")]
#[case::ifd_past_the_file(|i: &mut Vec<Img>| i[1].dims[0].0 = 99, "TIFF directory 99 of 5")]
// 1/32 nm a pixel: the offset saturates `i64`, the image's far edge past it
#[case::offset_past_i64(|i: &mut Vec<Img>| { i.truncate(2); i[1].view = (i64::MAX, 2000, 1, 1); }, "SCN: an image at")]
fn collections_refused(#[case] edit: fn(&mut Vec<Img>), #[case] want: &str) {
    let e = open_err("e.scn", &collection(edit));
    assert!(e.to_string().contains(want), "{e}");
}

/// A second macro, or an image without a place, leaves the main images as they are: the macro is
/// listed, and its reads give the reason.
#[rstest]
#[case::several_macros(true, "SCN: several macro images")]
#[case::no_view(false, "SCN: image without view")]
fn a_macro_that_is_not_known_fails_alone(#[case] second: bool, #[case] want: &str) {
    let mut bytes = collection(|i| {
        if second {
            i.push(bright((0, 0, 64000, 48000), vec![(0, 64, 48, 0)]));
        }
    });
    if !second {
        // the first image of the description is the macro
        let at = bytes.windows(5).position(|w| w == b"<view").unwrap();
        bytes[at + 1] = b'w';
    }
    let (s, _dir) = open_ok("macro.scn", &bytes);
    let (whole, _dir) = open_ok("whole.scn", &collection(|_| {}));
    let read = |s: &crate::api::Slide| {
        let r = crate::ReadRequest::at_level(0, 0, 0, 256, 192);
        s.read(r).unwrap().as_bytes().to_vec()
    };
    assert_eq!(sizes(&s), sizes(&whole));
    assert!(read(&s) == read(&whole));
    assert_eq!(s.associated().len(), 1);
    let e = s.read_associated("macro").unwrap_err();
    assert!(e.to_string().contains(want), "{e}");
}

/// An SCN description that lacks an element the levels are built from.
#[rstest]
#[case::no_collection("", "SCN: no collection")]
#[case::no_view(
    "<collection sizeX=\"64\" sizeY=\"48\"><image/></collection>",
    "SCN: no main image"
)]
fn descriptions_without_their_elements_are_refused(#[case] inner: &str, #[case] want: &str) {
    let xml = format!("<scn xmlns=\"{NS}\">{inner}</scn>");
    let bytes = tiled_tiff_strings(64, 48, 16, &[(270, &xml)], |_, _| vec![0; 16 * 16 * 3]);
    let e = open_err("e.scn", &bytes);
    assert!(e.to_string().contains(want), "{e}");
}

/// A collection whose size makes a level of no pixel, or of more than a TIFF image's side, is
/// refused: such a level would read nothing.
#[rstest]
#[case::empty(0, "a level of 0 pixels")]
#[case::negative(-64000, "a level of -256 pixels")]
#[case::huge(i64::MAX, "a level of 36893488147419100 pixels")]
fn collection_sizes_are_bounded(#[case] w: i64, #[case] want: &str) {
    let images = [
        Img {
            view: (0, 0, 1, 48000),
            light: "fluorescence",
            objective: "20",
            dims: vec![(0, 64, 48, 0)],
        },
        bright((4000, 2000, 8000, 6000), vec![(1, 32, 24, 0)]),
    ];
    let xml = scn_xml(w, 48000, &images);
    let mut wr = W::classic();
    let e0 = with(wr.rgb_tiled(64, 48, 16, area_px(0)), wr.ascii(270, &xml));
    let e1 = wr.rgb_tiled(32, 24, 16, area_px(1));
    let d = [wr.ifd(&e0), wr.ifd(&e1)];
    wr.chain(&d);
    let e = open_err("e.scn", &wr.finish());
    assert!(
        matches!(&e, Error::Corrupt(_)) && e.to_string().contains(want),
        "{e}"
    );
}

/// More main images than an area's `u16` number holds are refused before their directories are
/// read.
#[test]
fn main_images_past_65535_are_refused() {
    // the smallest main image: a view, brightfield, one dimension
    let main = "<image><view sizeX=\"8\" sizeY=\"6\" offsetX=\"1\" offsetY=\"1\"/>\
                <scanSettings><illuminationSettings><illuminationSource>brightfield\
                </illuminationSource></illuminationSettings></scanSettings><pixels>\
                <dimension sizeX=\"32\" sizeY=\"24\" ifd=\"0\"/></pixels></image>"
        .repeat(65_536);
    let xml = format!(
        "<scn xmlns=\"{NS}\"><collection sizeX=\"64\" sizeY=\"48\">{main}</collection></scn>"
    );
    let bytes = tiled_tiff_strings(64, 48, 16, &[(270, &xml)], |_, _| vec![0; 16 * 16 * 3]);
    let e = open_err("e.scn", &bytes);
    assert!(
        matches!(&e, Error::Unsupported { feature, .. } if feature.to_string().contains("65536 main images")),
        "{e}"
    );
    assert_eq!(e.kind(), ErrorKind::Unsupported);
}

/// The items of the levels and their spatial indices count against `tile_table_bytes`: a
/// budget of the items alone refuses the slide.
#[test]
fn placed_items_are_bounded_by_the_table_limit() {
    use crate::formats::placed::{ITEM_BYTES, index_roof};
    let (p, _dir) = write("items.scn", &collection(|_| {}));
    // level 0: 2 x 2 tiles and 1; level 1: 1 and 1
    let at = |n: u64| Limits {
        tile_table_bytes: ByteSize::bytes(n * ITEM_BYTES),
        ..Limits::DEFAULT
    };
    let open = |l: Limits| Engine::builder().limits(l).build().unwrap().open(&p);
    for n in [6, 7] {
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
    let mut room = at(7);
    room.tile_table_bytes = ByteSize::bytes(room.tile_table_bytes.as_bytes() + index_roof(7, 2));
    assert!(open(room).is_ok());
}

/// A main image numbers its tiles in 32 bits of a chunk number: one of 2^32 tiles (2^16 x 2^16
/// tiles of 16 pixels, its tile table never read) is refused at open, before its items are
/// charged or listed.
#[test]
fn a_main_image_of_2_32_tiles_is_refused() {
    let side = 1i64 << 20;
    let all = side * 250 + 2000;
    let images = [
        bright((0, 0, all, all), vec![(0, 64, 48, 0)]),
        bright(
            (1000, 1000, side * 250, side * 250),
            vec![(1, side, side, 0)],
        ),
    ];
    let xml = scn_xml(all, all, &images);
    let mut w = W::classic();
    let e0 = with(w.rgb_tiled(64, 48, 16, area_px(0)), w.ascii(270, &xml));
    let e1 = w.rgb_tiled(32, 32, 16, area_px(1));
    let e1 = tags(e1, vec![w.long(256, 1 << 20), w.long(257, 1 << 20)]);
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    let e = open_err("e.scn", &w.finish());
    assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
    assert!(
        e.to_string()
            .contains("SCN: a main image of 4294967296 tiles"),
        "{e}"
    );
}

/// `tests/robustness.rs`: a description nested too deep is not detected as Leica's (a generic
/// TIFF); `tests/fuzz.rs`: the Leica seed opens as Leica.
#[test]
fn deep_xml_is_a_generic_tiff_and_the_seed_is_leica() {
    let deep = format!(
        "<scn xmlns=\"{NS}\">{}{}</scn>",
        "<a>".repeat(100),
        "</a>".repeat(100)
    );
    let bytes = tiled_tiff_strings(32, 32, 16, &[(270, &deep)], |_, _| vec![0; 16 * 16 * 3]);
    let (s, _dir) = open_ok("deep.scn", &bytes);
    assert_eq!(s.info().flavor, "generic-tiff");
    let seed = include_bytes!("../../../../lamelle-testkit/data/seeds/slide/leica.scn");
    let (s, _dir) = open_ok("leica.scn", seed);
    assert_eq!(s.info().flavor, "leica");
}

/// A first directory that is not tiled is not Leica's, whatever its description.
#[test]
fn a_stripped_first_directory_is_not_leica() {
    let images = [bright((0, 0, 1000, 1000), vec![(0, 2, 2, 0)])];
    let xml = scn_xml(2000, 2000, &images);
    let mut w = W::classic();
    let data: Vec<u8> = (0..12).collect();
    let at = w.blob(&data);
    let mut e = w.rgb_tags(2, 2);
    for t in [w.long(273, at as u32), w.long(279, 12), w.ascii(270, &xml)] {
        e = with(e, t);
    }
    let d = w.ifd(&e);
    w.set_first(d);
    let (s, _dir) = open_ok("strip.scn", &w.finish());
    assert_eq!(s.info().flavor, "generic-tiff");
}

fn tags(e: Vec<Ent>, more: Vec<Ent>) -> Vec<Ent> {
    more.into_iter().fold(e, with)
}

/// `tiff.*` properties come from level 0's directory, not the first one.
#[test]
fn tiff_properties_of_level_0() {
    let images = [
        bright((0, 0, 64000, 48000), vec![(0, 64, 48, 0)]),
        bright((4000, 2000, 8000, 6000), vec![(1, 32, 24, 0)]),
    ];
    let xml = scn_xml(64000, 48000, &images);
    let mut w = W::classic();
    let e0 = tags(
        w.rgb_tiled(64, 48, 16, area_px(0)),
        vec![w.ascii(270, &xml), w.ascii(271, "Macro make")],
    );
    let e1 = tags(
        w.rgb_tiled(32, 24, 16, area_px(1)),
        vec![w.ascii(271, "Leica"), w.ascii(305, "SCN400")],
    );
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    let (s, dir) = open_ok("t.scn", &w.finish());
    assert_eq!(s.properties()["tiff.Make"], "Leica");
    assert_eq!(s.properties()["tiff.Software"], "SCN400");
    golden_summary!("leica", dir.0.join("t.scn"));
    let gold = golden!("leica", dir.0.join("t.scn")).unwrap();
    assert_eq!(s.properties(), gold.properties());
}

/// OpenSlide test data Leica-1.scn (`fmt/scn0.scn`): levels, properties, regions and the macro
/// as recorded; windows of each level over the main images.
#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn scn0_reads_as_recorded() {
    let p = slide("fmt/scn0.scn");
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "leica");
    let gold = golden!("leica", &p).unwrap();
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
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, gold.associated_images());
    for (i, _) in s.levels().iter().enumerate() {
        let regions = s.data_regions(i).unwrap();
        let gold_regions = gold.data_regions(i).unwrap();
        let got: Vec<_> = regions
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        let want: Vec<_> = gold_regions
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        assert_eq!(got, want, "level {i}");
        for r in &regions {
            // across each area's top-left corner, and its middle
            for (x, y) in [
                (r.x - 37, r.y - 21),
                (r.x + r.width as i64 / 2, r.y + r.height as i64 / 2),
            ] {
                let got = s
                    .read(crate::ReadRequest::at_level(i, x, y, 500, 300))
                    .unwrap();
                let want = gold.read_region(i, x, y, 500, 300).unwrap();
                assert_eq!(got.as_bytes(), &want.data[..], "level {i} at {x},{y}");
            }
        }
    }
    for n in gold.associated_images() {
        let m = s.read_associated(n).unwrap();
        let om = gold.read_associated_image(n).unwrap();
        assert_eq!((m.width(), m.height()), (om.width, om.height));
        assert_eq!(m.as_bytes(), &om.data[..]);
    }
}
