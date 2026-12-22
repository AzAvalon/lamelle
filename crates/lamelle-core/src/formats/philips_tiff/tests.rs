//! The Philips TIFF driver: the Philips and detection cases of the TIFF vendors, the XML
//! images and a deep XML, on files written byte by byte; the real slide of this machine.

use base64::Engine as _;
use lamelle_testkit::{
    slides::{MACRO_JPEG, slide},
    tiff::{Ent, W, px, with, write},
};
use rstest::rstest;

use crate::{
    api::{Engine, Slide},
    core::{
        error::{Error, ErrorKind},
        source::{Container, Vendor},
    },
    formats::tiff::testutil::{check_two_tile_slide, two_tile_file},
};

fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// Every pixel of a window of `level`: `want(x, y)` (`None`: white).
fn check_window(
    s: &Slide,
    level: usize,
    (x, y, w, h): (i64, i64, u32, u32),
    want: impl Fn(i64, i64) -> Option<[u8; 3]>,
) {
    let img = s
        .read(crate::ReadRequest::at_level(level, x, y, w, h))
        .unwrap();
    let data = img.as_bytes();
    for yy in 0..i64::from(h) {
        for xx in 0..i64::from(w) {
            let got = &data[((yy * i64::from(w) + xx) * 3) as usize..][..3];
            let want = want(x + xx, y + yy).unwrap_or([255; 3]);
            assert_eq!(got, want, "level {level} pixel {},{}", x + xx, y + yy);
        }
    }
}

/// The pattern sampled every `scale` pixels inside a `w`x`h` level.
fn pattern(w: u32, h: u32, scale: u32) -> impl Fn(i64, i64) -> Option<[u8; 3]> {
    move |x, y| {
        (x >= 0 && y >= 0 && x < i64::from(w) && y < i64::from(h))
            .then(|| px(x as u32 * scale, y as u32 * scale))
    }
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

fn open(name: &str, bytes: &[u8]) -> (crate::Result<Slide>, lamelle_testkit::slides::TempDir) {
    let (p, dir) = write(name, bytes);
    (engine().open(&p), dir)
}

fn open_err(bytes: &[u8]) -> Error {
    match open("e.tif", bytes).0 {
        Ok(s) => panic!("opened as {}", s.info().flavor),
        Err(e) => e,
    }
}

fn open_ok(name: &str, bytes: &[u8]) -> (Slide, lamelle_testkit::slides::TempDir) {
    let (s, dir) = open(name, bytes);
    (s.unwrap_or_else(|e| panic!("{name}: {e}")), dir)
}

const APERIO: &str =
    "Aperio Image Library v12.0.15\r\n64x48 [0,0 64x48] (16x16) RAW|AppMag = 20|MPP = 0.5";

const PHILIPS_XML: &str = r#"<?xml version="1.0"?><DataObject ObjectType="DPUfsImport"><Attribute Name="DICOM_MANUFACTURER">PHILIPS</Attribute></DataObject>"#;

// --- detection ---

/// The driver a TIFF is read by when its tags match several: the order OpenSlide tries them in.
#[rstest]
#[case::aperio_over_philips(vec![ascii(270, APERIO), ascii(305, "Philips DP v1.0")], "aperio")]
#[case::philips(vec![ascii(305, "Philips DP v1.0"), ascii(270, PHILIPS_XML)], "philips")]
#[case::aperio_is_case_sensitive(vec![ascii(270, "aperio Image Library|MPP = 1")], "generic-tiff")]
fn the_first_matching_vendor_wins(#[case] tags: Vec<Ent>, #[case] flavor: &str) {
    let (s, _dir) = open_ok("detect.tif", &two_levels(tags));
    assert_eq!(s.info().flavor, flavor);
    assert_eq!(s.info().container, Container::Tiff);
    check_window(&s, 0, (0, 0, 64, 48), pattern(64, 48, 1));
}

/// Software "Philips..." without the Philips XML (a `DPUfsImport` DataObject as the root), or
/// that XML without the software, is a generic TIFF.
#[rstest]
#[case::no_description(vec![ascii(305, "Philips Scanner Software 1.0")])]
#[case::plain_description(vec![ascii(305, "Philips"), ascii(270, "scanned at 40x")])]
#[case::other_xml(vec![ascii(305, "Philips"), ascii(270, "<?xml version=\"1.0\"?><Other/>")])]
#[case::other_root_naming_it(vec![
    ascii(305, "Philips"),
    ascii(270, r#"<DataObject ObjectType="Other"><Attribute Name="DPUfsImport"/></DataObject>"#),
])]
#[case::xml_without_software(vec![ascii(270, PHILIPS_XML)])]
#[case::other_software(vec![ascii(305, "Aperio"), ascii(270, PHILIPS_XML)])]
fn philips_software_without_philips_xml_is_generic(#[case] tags: Vec<Ent>) {
    let (s, _dir) = open_ok("philips-ish.tif", &two_levels(tags));
    assert_eq!(s.info().flavor, "generic-tiff");
    check_window(&s, 0, (0, 0, 64, 48), pattern(64, 48, 1));
}

/// A Philips TIFF whose description names the Philips XML but does not parse: the slide's error,
/// not another format.
#[test]
fn philips_xml_that_does_not_parse_is_refused() {
    let bytes = two_levels(vec![
        ascii(305, "Philips DP v1.0"),
        ascii(270, r#"<DataObject ObjectType="DPUfsImport"><Attribute>"#),
    ]);
    let e = open_err(&bytes);
    assert!(
        matches!(&e, Error::Corrupt(_)) && e.to_string().contains("Philips XML: "),
        "{e}"
    );
}

/// `tests/robustness.rs`: a Philips description nested past the limit is refused before
/// roxmltree parses it (it recurses), and the slide fails to open.
#[test]
fn deep_philips_xml_is_refused() {
    let xml = format!(
        "<?xml version=\"1.0\"?><DataObject ObjectType=\"DPUfsImport\">{}{}</DataObject>",
        "<a>".repeat(10_000),
        "</a>".repeat(10_000)
    );
    let bytes = two_levels(vec![ascii(270, &xml), ascii(305, "Philips DP v1.0")]);
    let e = open_err(&bytes);
    assert!(e.to_string().contains("nested deeper"), "{e}");
}

// --- the XML images ---

/// The level's tile and the absent one, the data regions, a `Macro` directory, the ICC
/// profile of level 0.
#[test]
fn reads_tiles_regions_and_associated_images() {
    let philips = vec![ascii(305, "Philips DP v1.0"), ascii(270, PHILIPS_XML)];
    let bytes = two_tile_file([9, 99, 199], philips, vec![ascii(270, "Macro")]);
    let (s, _dir) = open_ok("two.tiff", &bytes);
    assert_eq!(s.info().vendor, Some(Vendor::Philips));
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["macro"]);
    check_two_tile_slide(&s, [9, 99, 199], "macro");
}

/// A read of an associated image's directory failing (the storage: it may read next time) fails
/// the open; it is not taken for a damaged image, left out.
/// Each awaited step of the open fails in turn: every open either fails or has the macro.
#[test]
fn a_storage_fault_on_a_philips_associated_image_fails_the_open() {
    use crate::formats::restart_damage::{faults_leave_nothing_out, open_each_step_failing};
    let philips = vec![ascii(305, "Philips DP v1.0"), ascii(270, PHILIPS_XML)];
    let bytes = two_tile_file([9, 99, 199], philips, vec![ascii(270, "Macro")]);
    let (clean, _dir) = open_ok("assoc-clean.tiff", &bytes);
    let names: Vec<&str> = clean.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["macro"]);
    faults_leave_nothing_out("assoc.tiff", bytes.clone());
    let opens = open_each_step_failing(&[("assoc.tiff", bytes)], "assoc.tiff");
    assert!(opens.len() > 3, "{} steps", opens.len());
    assert!(opens.iter().any(Result::is_err));
    for (k, r) in opens.iter().enumerate() {
        match r {
            Ok(s) => {
                assert_eq!(s.info().flavor, "philips", "step {k}");
                let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
                assert_eq!(names, ["macro"], "step {k}");
            }
            Err(e) => assert_eq!(e.kind(), ErrorKind::Retryable, "step {k}: {e}"),
        }
    }
}

// --- Philips cases of tests/tiff_vendors.rs ---

/// Philips XML with a label image of `label` base64 text and the pixel spacings of each level.
fn philips_xml(label: &str, spacings: &[&str]) -> String {
    let reps: String = spacings
        .iter()
        .map(|s| {
            format!(
                r#"<DataObject ObjectType="PixelDataRepresentation"><Attribute Name="DICOM_PIXEL_SPACING">{s}</Attribute></DataObject>"#
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0"?><DataObject ObjectType="DPUfsImport"><Attribute Name="PIM_DP_SCANNED_IMAGES"><Array><DataObject ObjectType="DPScannedImage"><Attribute Name="PIM_DP_IMAGE_TYPE">WSI</Attribute><Attribute Name="PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE"><Array>{reps}</Array></Attribute></DataObject><DataObject ObjectType="DPScannedImage"><Attribute Name="PIM_DP_IMAGE_TYPE">LABELIMAGE</Attribute><Attribute Name="PIM_DP_IMAGE_DATA">{label}</Attribute></DataObject></Array></Attribute></DataObject>"#
    )
}

fn philips(label: &str, spacings: &[&str]) -> Vec<u8> {
    two_levels(vec![
        ascii(305, "Philips DP v1.0"),
        ascii(270, &philips_xml(label, spacings)),
    ])
}

fn base64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

/// The label image of the Philips XML (base64 JPEG): decoded when asked, with the recorded
/// pixels; damaged base64 or a stream that is not a JPEG fails that read only. The
/// open finds them damaged (it decodes the image for its size): listed with no pixels, their
/// error returned when read, of the recorded kind.
#[test]
fn philips_xml_label_image() {
    let ok = base64(MACRO_JPEG);
    let (s, dir) = open_ok("philips.tiff", &philips(&ok, &[]));
    assert_eq!(s.info().flavor, "philips");
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["label"]);
    assert_eq!(
        (s.associated()[0].width, s.associated()[0].height),
        (24, 16)
    );
    let l = s.read_associated("label").unwrap();
    assert_eq!(
        (l.width(), l.height(), l.as_bytes().len()),
        (24, 16, 24 * 16 * 3)
    );
    // the same image decodes to the recorded pixels
    golden_summary!("philips_tiff", dir.0.join("philips.tiff"));
    let gold = golden!("philips_tiff", dir.0.join("philips.tiff")).unwrap();
    let want = gold.read_associated_image("label").unwrap();
    assert_eq!(l.as_bytes(), &want.data[..]);
    // the label read twice: the XML read again each time
    assert_eq!(s.read_associated("label").unwrap().as_bytes(), l.as_bytes());

    let (s, _dir) = open_ok("philips-bad64.tiff", &philips("@@not base64@@", &[]));
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["label"]);
    assert_eq!(associated_size(&s), (0, 0));
    let e = s.read_associated("label").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::BadInput);
    assert!(e.to_string().contains("label: base64"), "{e}");
    check_window(&s, 0, (0, 0, 64, 48), pattern(64, 48, 1));

    let (s, _dir) = open_ok("philips-notjpeg.tiff", &philips(&base64(&[7u8; 300]), &[]));
    assert_eq!(associated_size(&s), (0, 0));
    let e = s.read_associated("label").unwrap_err();
    // a decode error from the JPEG decoder
    assert!(
        matches!(&e, Error::Shared(inner) if matches!(**inner, Error::Decode { .. })),
        "{e:?}"
    );
    assert!(e.to_string().contains("JPEG"), "{e}");
    check_window(&s, 1, (0, 0, 32, 24), pattern(32, 24, 2));

    // an empty image element: listed, and not there when read
    let (s, _dir) = open_ok("philips-empty.tiff", &philips("", &[]));
    assert_eq!(associated_size(&s), (0, 0));
    let e = s.read_associated("label").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Caller);
    assert!(e.to_string().contains("label"), "{e}");
}

/// The listed size of the slide's only associated image.
fn associated_size(s: &Slide) -> (u64, u64) {
    let [a] = s.associated() else {
        panic!("{} associated images", s.associated().len())
    };
    (u64::from(a.width), u64::from(a.height))
}

/// A label JPEG whose frame declares a width or height of 0 (a DNL height, or damaged): a header
/// failure, listed with size 0 and a decode error on each read, as
/// recorded.
#[rstest]
#[case::height_0(3)]
#[case::width_0(5)]
fn a_label_jpeg_frame_of_size_0_is_a_header_failure(#[case] field: usize) {
    let mut jpeg = MACRO_JPEG.to_vec();
    let sof = jpeg
        .windows(2)
        .position(|m| m == [0xff, 0xc0])
        .expect("SOF0");
    // SOF0: marker, length (2), precision (1), height (2), width (2)
    jpeg[sof + 2 + field..][..2].copy_from_slice(&[0, 0]);
    let (s, dir) = open_ok("philips-size0.tiff", &philips(&base64(&jpeg), &[]));
    assert_eq!(associated_size(&s), (0, 0));
    for _ in 0..2 {
        let e = s.read_associated("label").unwrap_err();
        assert!(
            matches!(&e, Error::Shared(inner) if matches!(**inner, Error::Decode { .. })),
            "{e:?}"
        );
        assert_eq!(e.kind(), ErrorKind::BadInput);
        assert!(e.to_string().contains("JPEG"), "{e}");
    }
    check_window(&s, 0, (0, 0, 64, 48), pattern(64, 48, 1));
    // as recorded: the same kind of error, from the decoder
    golden_summary!("philips_tiff", dir.0.join("philips-size0.tiff"));
    let gold = golden!("philips_tiff", dir.0.join("philips-size0.tiff")).unwrap();
    let gold_err = gold.read_associated_image("label").unwrap_err();
    assert!(gold_err.is("Decode/Jpeg"), "{gold_err:?}");
}

/// A `Label` directory wins over the label of the XML.
#[test]
fn a_label_directory_wins_over_the_xml() {
    let mut w = W::classic();
    let e0 = w.rgb_tiled(64, 48, 16, px);
    let e0 = with(e0, w.ascii(305, "Philips DP v1.0"));
    let e0 = with(e0, w.ascii(270, &philips_xml(&base64(MACRO_JPEG), &[])));
    let data: Vec<u8> = (0..4 * 3 * 3).map(|i| i as u8).collect();
    let at = w.blob(&data);
    let mut label = w.rgb_tags(4, 3);
    for e in [
        w.long(273, at as u32),
        w.long(279, data.len() as u32),
        w.ascii(270, "Label of the slide"),
    ] {
        label = with(label, e);
    }
    let d = [w.ifd(&e0), w.ifd(&label)];
    w.chain(&d);
    let (s, _dir) = open_ok("label-dir.tiff", &w.finish());
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["label"]);
    let l = s.read_associated("label").unwrap();
    assert_eq!((l.width(), l.height()), (4, 3));
    assert_eq!(l.as_bytes(), &data[..]);
}

/// Pixel spacings that give each level an integer downsample set the level sizes: level 0
/// divided by it, which clips the padding of the TIFF level (32 x 24 here).
#[rstest]
#[case::two(r#""0.0005" "0.0005""#, (32, 24), 2.0)]
#[case::three_clips(r#""0.00075" "0.00075""#, (21, 16), 3.0)]
#[case::rounded(r#""0.00055" "0.00045""#, (32, 24), 2.0)]
fn philips_spacings_give_the_downsamples(
    #[case] level1: &str,
    #[case] size: (u64, u64),
    #[case] ds: f64,
) {
    let (s, _dir) = open_ok(
        "spacing.tiff",
        &philips("", &[r#""0.00025" "0.00025""#, level1]),
    );
    let l = &s.levels()[1];
    assert_eq!((l.width, l.height, l.downsample), (size.0, size.1, ds));
    check_window(
        &s,
        1,
        (0, 0, 32, 24),
        pattern(size.0 as u32, size.1 as u32, 2),
    );
}

/// A level padded by whole columns of tiles: the rows of its tile table keep the TIFF's columns,
/// which the smaller size of the pixel spacings does not change. Every tile has a colour of its
/// own; one of the second row and those of the padding are absent.
#[test]
fn philips_padding_columns_stay_in_the_tile_table() {
    const T: u32 = 512;
    // level 0 of 2816 x 1536 and its half in 4 x 3 tiles, 2048 x 1536: true size 1408 x 768
    let spacings = [r#""0.00025" "0.00025""#, r#""0.0005" "0.0005""#];
    let color = |i: u32| [(i * 20) as u8, 100, 7];
    let mut w = W::classic();
    let level = |w: &mut W, width: u32, stored: &dyn Fn(u32) -> bool| {
        let mut e = w.rgb_tags(width, 1536);
        let n = width.div_ceil(T) * 3;
        let (mut offsets, mut counts) = (Vec::new(), Vec::new());
        for i in 0..n {
            let tile = color(i).repeat((T * T) as usize);
            offsets.push(if stored(i) { w.blob(&tile) } else { 0 });
            counts.push(if stored(i) { tile.len() as u64 } else { 0 });
        }
        e.extend([
            w.long(322, T),
            w.long(323, T),
            w.offsets(324, &offsets),
            w.offsets(325, &counts),
        ]);
        e
    };
    let mut e0 = level(&mut w, 2816, &|_| true);
    e0 = with(e0, ascii(305, "Philips DP v1.0"));
    e0 = with(e0, ascii(270, &philips_xml("", &spacings)));
    let e1 = level(&mut w, 2048, &|i| i % 4 != 3 && i != 5);
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    let (s, _dir) = open_ok("padded.tiff", &w.finish());
    let l = &s.levels()[1];
    assert_eq!((l.width, l.height, l.downsample), (1408, 768, 2.0));
    // tile (column, row) is entry `4 * row + column` of the table
    for (x, y, want) in [
        (0, 0, Some(color(0))),
        (1100, 0, Some(color(2))),
        (0, 600, Some(color(4))),
        (600, 600, None),
        (1100, 600, Some(color(6))),
    ] {
        check_window(&s, 1, (x, y, 4, 4), |_, _| want);
    }
    // the tiles held touch around the absent one: one box, of the level's own size
    let regions = s.data_regions(1).unwrap();
    let boxes: Vec<_> = regions
        .iter()
        .map(|r| (r.x, r.y, r.width, r.height))
        .collect();
    assert_eq!(boxes, [(0, 0, 1408, 768)]);
}

/// Pixel spacings that give no usable downsample are ignored: the levels keep their TIFF sizes.
#[rstest]
#[case::zero(r#""0" "0""#)]
#[case::negative(r#""-0.0005" "-0.0005""#)]
#[case::nan(r#""nan" "nan""#)]
#[case::tiny(r#""0.000001" "0.000001""#)]
// a downsample of 1: a level as large as level 0, more than the TIFF level holds
#[case::same_as_level_0(r#""0.00025" "0.00025""#)]
#[case::extra_word(r#""0.0005" "0.0005" "mm""#)]
fn philips_unusable_spacings_are_ignored(#[case] level1: &str) {
    let (s, _dir) = open_ok(
        "spacing.tiff",
        &philips("", &[r#""0.00025" "0.00025""#, level1]),
    );
    let sizes: Vec<_> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(sizes, [(64, 48), (32, 24)]);
    check_window(&s, 1, (0, 0, 32, 24), pattern(32, 24, 2));
}

/// Spacings are used only when there is one per level: three, or one, on a two-level file are
/// ignored, even when the first two would give another size (a downsample of 3 here).
#[rstest]
#[case::three(&[r#""0.00025" "0.00025""#, r#""0.00075" "0.00075""#, r#""0.001" "0.001""#])]
#[case::one(&[r#""0.00025" "0.00025""#])]
fn philips_spacings_not_one_per_level_are_ignored(#[case] spacings: &[&str]) {
    let (s, dir) = open_ok("spacing-count.tiff", &philips("", spacings));
    let levels: Vec<_> = s
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample))
        .collect();
    assert_eq!(levels, [(64, 48, 1.0), (32, 24, 2.0)]);
    check_window(&s, 1, (0, 0, 32, 24), pattern(32, 24, 2));
    golden_summary!("philips_tiff", dir.0.join("spacing-count.tiff"));
    let gold = golden!("philips_tiff", dir.0.join("spacing-count.tiff")).unwrap();
    let gold: Vec<_> = gold
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample))
        .collect();
    assert_eq!(levels, gold);
}

/// A `Label` or `Macro` directory that cannot be read (here 0 pixels wide) is skipped, not fatal:
/// the label of the XML is listed in its place, as recorded.
#[test]
fn a_damaged_label_directory_is_skipped() {
    let mut w = W::classic();
    let e0 = w.rgb_tiled(64, 48, 16, px);
    let e0 = with(e0, w.ascii(305, "Philips DP v1.0"));
    let e0 = with(e0, w.ascii(270, &philips_xml(&base64(MACRO_JPEG), &[])));
    let data: Vec<u8> = (0..4 * 3 * 3).map(|i| i as u8).collect();
    let at = w.blob(&data);
    let mut dirs = vec![w.ifd(&e0)];
    for desc in ["Label of the slide", "Macro of the slide"] {
        let mut d = w.rgb_tags(4, 3);
        for e in [
            w.long(256, 0),
            w.long(273, at as u32),
            w.long(279, data.len() as u32),
            w.ascii(270, desc),
        ] {
            d = with(d, e);
        }
        dirs.push(w.ifd(&d));
    }
    w.chain(&dirs);
    let (s, dir) = open_ok("damaged-label-dir.tiff", &w.finish());
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["label"]);
    assert_eq!(associated_size(&s), (24, 16));
    let l = s.read_associated("label").unwrap();
    assert_eq!((l.width(), l.height()), (24, 16));
    check_window(&s, 0, (0, 0, 64, 48), pattern(64, 48, 1));
    golden_summary!("philips_tiff", dir.0.join("damaged-label-dir.tiff"));
    let gold = golden!("philips_tiff", dir.0.join("damaged-label-dir.tiff")).unwrap();
    assert_eq!(names, gold.associated_images());
}

/// The XML properties, `openslide.mpp-*` from the WSI pixel spacing (millimetres, row then
/// column) and the objective power from the derivation description.
#[test]
fn philips_properties() {
    let xml = r#"<?xml version="1.0"?><DataObject ObjectType="DPUfsImport"><Attribute Name="DICOM_MANUFACTURER">PHILIPS</Attribute><Attribute Name="DICOM_DERIVATION_DESCRIPTION">tiff-levels=40,20</Attribute><Attribute Name="PIM_DP_SCANNED_IMAGES"><Array><DataObject ObjectType="DPScannedImage"><Attribute Name="PIM_DP_IMAGE_TYPE">WSI</Attribute><Attribute Name="DICOM_PIXEL_SPACING">"0.0005" "0.00025"</Attribute></DataObject></Array></Attribute></DataObject>"#;
    let (s, _dir) = open_ok(
        "props.tiff",
        &two_levels(vec![ascii(305, "Philips DP v1.0"), ascii(270, xml)]),
    );
    let p = s.properties();
    assert_eq!(p["openslide.vendor"], "philips");
    assert_eq!(p["philips.DICOM_MANUFACTURER"], "PHILIPS");
    assert_eq!(p["philips.PIM_DP_IMAGE_TYPE"], "WSI");
    assert_eq!(p["openslide.mpp-x"], "0.25");
    assert_eq!(p["openslide.mpp-y"], "0.5");
    assert_eq!(p["openslide.objective-power"], "40");
    assert!(!p.contains_key("tiff.ImageDescription"));
    assert_eq!(s.info().mpp, Some((0.25, 0.5)));
    assert_eq!(s.info().objective_power, Some(40.0));
    // the same map as recorded
    let (p2, _d2) = write(
        "props.tiff",
        &two_levels(vec![ascii(305, "Philips DP v1.0"), ascii(270, xml)]),
    );
    golden_summary!("philips_tiff", &p2);
    let gold = golden!("philips_tiff", &p2).unwrap();
    assert_eq!(gold.properties(), s.properties());
}

/// The OpenSlide test slide `philips-tiff/Philips-2.tiff`, level sizes from
/// the pixel spacings, mpp, a read at the middle of the first four levels, every associated
/// image; levels, properties and associated sizes as recorded.
#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn philips_2() {
    let p = slide("philips-tiff/Philips-2.tiff");
    let s = engine().open(&p).unwrap();
    let got: Vec<(u64, u64)> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(
        &got[..4],
        [
            (97280, 217600),
            (48640, 108800),
            (24320, 54400),
            (12160, 27200)
        ]
    );
    assert!((s.info().mpp.unwrap().0 - 0.243094).abs() < 1e-6);
    for (i, l) in s.levels().iter().enumerate().take(4) {
        let img = s
            .read(crate::ReadRequest::at_level(
                i,
                l.width as i64 / 2,
                l.height as i64 / 2,
                300,
                200,
            ))
            .unwrap();
        assert_eq!(img.as_bytes().len(), 300 * 200 * 3);
    }
    let gold = golden!("philips_tiff", &p).unwrap();
    let gold_levels: Vec<(u64, u64, f64)> = gold
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample))
        .collect();
    let levels: Vec<(u64, u64, f64)> = s
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample))
        .collect();
    assert_eq!(levels, gold_levels);
    assert_eq!(s.properties(), gold.properties());
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, gold.associated_images());
    for a in s.associated() {
        let img = s.read_associated(&a.name).unwrap();
        let o = gold.read_associated_image(&a.name).unwrap();
        assert_eq!(
            (img.width(), img.height()),
            (o.width, o.height),
            "{}",
            a.name
        );
    }
}
