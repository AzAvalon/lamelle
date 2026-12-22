//! The Huron driver: a slide written here, the Huron case of the TIFF vendors; the OpenSlide
//! samples of this machine.

use lamelle_testkit::{
    slides::{TempDir, hash, pixel, slide, tiled_tiff},
    tiff::{Ent, W, px, with, write},
};
use rstest::rstest;

use crate::{
    api::{Engine, Slide},
    core::{
        error::{Error, ErrorKind},
        source::Vendor,
    },
    formats::{
        restart_damage::faults_leave_nothing_out,
        tiff::testutil::{check_two_tile_slide, two_tile_file},
    },
};

fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// Tiled RGB TIFF of `w`x`h` ([`pixel`] pattern, 64-pixel tiles) with a `Make`, a description of
/// `key = value` lines and 25000 pixels per centimetre (0.4 µm), their values after the
/// directory.
fn huron_bytes(make: &str, w: u32, h: u32) -> Vec<u8> {
    let t = 64;
    let tile = |c: u32, r: u32| {
        let mut d = Vec::with_capacity((t * t * 3) as usize);
        for y in 0..t {
            for x in 0..t {
                d.extend_from_slice(&pixel(i64::from(c * t + x), i64::from(r * t + y)));
            }
        }
        d
    };
    let desc = "Scan Size = 2.41x4.20 mm\nResolution = 0.40 um\nno pair here\nDeviceID = LE176\n";
    let make = format!("{make}\0").into_bytes();
    let desc = format!("{desc}\0").into_bytes();
    let res = [25000u32.to_le_bytes(), 1u32.to_le_bytes()].concat();
    let tags = |at: u32| {
        let (m, d, r) = (
            at,
            at + make.len() as u32,
            at + (make.len() + desc.len()) as u32,
        );
        [
            (270, 2, desc.len() as u32, d),
            (271, 2, make.len() as u32, m),
            (282, 5, 1, r),
            (283, 5, 1, r),
            (296, 3, 1, 3),
        ]
    };
    // the values go at the end: the file's length does not depend on them
    let at = tiled_tiff(w, h, t, &tags(0), tile).len() as u32;
    let mut f = tiled_tiff(w, h, t, &tags(at), tile);
    f.extend_from_slice(&make);
    f.extend_from_slice(&desc);
    f.extend_from_slice(&res);
    f
}

fn open_ok(name: &str, bytes: &[u8]) -> (Slide, TempDir) {
    let (p, dir) = write(name, bytes);
    let s = engine().open(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
    (s, dir)
}

#[test]
fn make_huron_is_a_huron_slide() {
    let (s, _d) = open_ok(
        "synthetic.tif",
        &huron_bytes("Huron Digital Pathology", 300, 200),
    );
    assert_eq!(s.info().flavor, "huron");
    assert_eq!(s.info().vendor, Some(Vendor::Huron));
    assert_eq!((s.levels()[0].width, s.levels()[0].height), (300, 200));
    assert_eq!(s.info().mpp, Some((0.4, 0.4)));
    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "huron");
    assert_eq!(props["huron.Scan Size"], "2.41x4.20 mm");
    assert_eq!(props["huron.Resolution"], "0.40 um");
    assert_eq!(props["huron.DeviceID"], "LE176");
    assert_eq!(props["tiff.Make"], "Huron Digital Pathology");
    // as OpenSlide: the description is in the huron.* properties only
    assert!(!props.contains_key("openslide.comment"));
    assert!(!props.contains_key("tiff.ImageDescription"));
    assert!(!props.contains_key("openslide.objective-power"));
    assert_eq!(s.info().objective_power, None);
    let img = s
        .read(crate::ReadRequest::at_level(0, 250, 150, 50, 50))
        .unwrap();
    assert_eq!(&img.as_bytes()[(49 * 50 + 49) * 3..][..3], &pixel(299, 199));
}

#[test]
fn other_make_is_generic_tiff() {
    let (s, _d) = open_ok("other.tif", &huron_bytes("Hurricane Imaging", 300, 200));
    assert_eq!(s.info().flavor, "generic-tiff");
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

const PHILIPS_XML: &str = r#"<?xml version="1.0"?><DataObject ObjectType="DPUfsImport"><Attribute Name="DICOM_MANUFACTURER">PHILIPS</Attribute></DataObject>"#;

/// `tests/tiff_vendors.rs`: Huron before Philips (OpenSlide's order), a `Make` that only looks
/// like Huron's is a generic TIFF; the levels read.
#[rstest]
#[case::huron_over_philips(
    vec![ascii(271, "Huron Digital"), ascii(305, "Philips"), ascii(270, PHILIPS_XML)],
    "huron"
)]
#[case::make_not_huron(vec![ascii(271, "Hur0n")], "generic-tiff")]
fn the_first_matching_vendor_wins(#[case] tags: Vec<Ent>, #[case] flavor: &str) {
    let (s, _dir) = open_ok("detect.tif", &two_levels(tags));
    assert_eq!(s.info().flavor, flavor);
    let img = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 64, 48))
        .unwrap();
    for (i, got) in img.as_bytes().chunks(3).enumerate() {
        let (x, y) = (i as u32 % 64, i as u32 / 64);
        assert_eq!(got, px(x, y), "pixel {x},{y}");
    }
}

/// A first directory that is not tiled is not Huron's, whatever its `Make`.
#[test]
fn a_stripped_first_directory_is_not_huron() {
    let mut w = W::classic();
    let data: Vec<u8> = (0..4 * 3 * 3).map(|i| i as u8).collect();
    let at = w.blob(&data);
    let mut e = w.rgb_tags(4, 3);
    for t in [
        w.long(273, at as u32),
        w.long(279, data.len() as u32),
        w.ascii(271, "Huron Digital"),
    ] {
        e = with(e, t);
    }
    let d = w.ifd(&e);
    w.set_first(d);
    let (s, _dir) = open_ok("strips.tif", &w.finish());
    assert_eq!(s.info().flavor, "generic-tiff");
}

/// As OpenSlide, a volume (ImageDepth other than 1, 0 included) in any directory is refused.
#[rstest]
#[case::four(4)]
#[case::zero(0)]
fn volumes_are_refused(#[case] depth: u32) {
    let w = W::classic();
    let bytes = two_levels(vec![ascii(271, "Huron Digital"), w.long(32997, depth)]);
    let (p, _dir) = write("volume.tif", &bytes);
    let e = match engine().open(&p) {
        Ok(s) => panic!("opened as {}", s.info().flavor),
        Err(e) => e,
    };
    assert!(
        matches!(&e, Error::Unsupported { feature, .. } if feature.to_string().contains(&format!("ImageDepth {depth}"))),
        "{e}"
    );
    assert_eq!(e.kind(), ErrorKind::Unsupported);
}

/// The level's tile and the absent one, the data regions, the second directory as the
/// thumbnail, the ICC profile of level 0.
#[test]
fn reads_tiles_regions_and_associated_images() {
    let w = W::classic();
    let bytes = two_tile_file([9, 99, 199], vec![w.ascii(271, "Huron Digital")], vec![]);
    let (s, _dir) = open_ok("two.tif", &bytes);
    assert_eq!(s.info().flavor, "huron");
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["thumbnail"]);
    check_two_tile_slide(&s, [9, 99, 199], "thumbnail");
}

/// The storage failing on the thumbnail's directory fails the open: it is not a damaged image,
/// left out.
#[test]
fn a_storage_fault_on_an_associated_image_fails_the_open() {
    let w = W::classic();
    let bytes = two_tile_file([9, 99, 199], vec![w.ascii(271, "Huron Digital")], vec![]);
    faults_leave_nothing_out("huron.tif", bytes);
}

/// A sample of OpenSlide's test data: levels, MPP, properties, associated images, and two
/// level-0 windows (one at the bottom-right corner) against OpenSlide's pixels; properties and
/// pixels as recorded.
fn sample(rel: &str, levels: &[(u64, u64)], mpp: f64, windows: [((i64, i64, u32, u32), u64); 2]) {
    let p = slide(rel);
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "huron", "{rel}");
    let got: Vec<_> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(got, levels, "{rel}");
    assert_eq!(s.info().mpp, Some((mpp, mpp)), "{rel}");
    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "huron");
    assert_eq!(props["huron.Resolution"], format!("{mpp:.2} um"));
    assert_eq!(props["huron.DeviceID"], "LE176");
    assert_eq!(props["tiff.Model"], "LE176");
    let (w0, h0) = levels[0];
    assert_eq!(props["huron.Image Dimensions"], format!("{w0}x{h0} Pixels"));
    golden_summary!("huron", &p);
    let gold = golden!("huron", &p).unwrap();
    assert_eq!(s.properties(), gold.properties(), "{rel}");
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["thumbnail", "label", "macro"]);
    let size = |n| {
        let i = s.read_associated(n).unwrap();
        (u64::from(i.width()), u64::from(i.height()))
    };
    // the thumbnail is the size of the smallest level
    assert_eq!(size("thumbnail"), levels[2]);
    assert_eq!(size("label"), (250, 230));
    assert_eq!(size("macro"), (273, 530));
    // uncompressed windows are compared with OpenSlide's hashes, JPEG windows with the recorded
    // answers
    let raw = rel.contains("Uncompressed");
    for ((x, y, w, h), want) in windows {
        let img = s.read(crate::ReadRequest::at_level(0, x, y, w, h)).unwrap();
        assert_eq!(img.as_bytes().len(), (w * h * 3) as usize, "{rel}");
        if raw {
            assert_eq!(hash(img.as_bytes()), want, "{rel} window at ({x}, {y})");
        } else {
            let gold = gold.read_region(0, x, y, w, h).unwrap();
            assert_eq!(img.as_bytes(), &gold.data[..], "{rel} window at ({x}, {y})");
        }
    }
}

#[rstest]
#[case::jpeg_20x(
    "huron/Huron-1.tif",
    &[(6022, 10503), (1506, 2626), (377, 657)],
    0.4,
    [
        ((1234, 4321, 333, 777), 0xb8ee27e62bbff7e9),
        ((5765, 10374, 257, 129), 0x6a495f58c30e534d),
    ]
)]
#[case::jpeg_40x(
    "huron/Huron-1-40x.tif",
    &[(12040, 21006), (3010, 5252), (753, 1313)],
    0.2,
    [
        ((1234, 4321, 333, 777), 0x40ad27cac0a106d3),
        ((11783, 20877, 257, 129), 0x43467ac3642b12e7),
    ]
)]
#[case::uncompressed_20x(
    "huron/Huron-1-Uncompressed.tif",
    &[(6022, 10503), (1506, 2626), (377, 657)],
    0.4,
    [
        ((1234, 4321, 333, 777), 0x30b37878e7a5705a),
        ((5765, 10374, 257, 129), 0x9d3cc464fee0e403),
    ]
)]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn openslide_samples(
    #[case] rel: &str,
    #[case] levels: &[(u64, u64)],
    #[case] mpp: f64,
    #[case] windows: [((i64, i64, u32, u32), u64); 2],
) {
    sample(rel, levels, mpp, windows);
}
