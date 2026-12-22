//! The OME-TIFF driver: OME-TIFF cases of the TIFF vendors and damaged files, on files written
//! here; the real slide of this machine.

use lamelle_testkit::{
    slides::{Dir, TempDir, pixel, slide, tiff_dirs},
    tiff::{Ent, IFD, Val, W, px, with, write},
};
use rstest::rstest;

use crate::{
    api::{Engine, Slide},
    core::{
        error::{Error, ErrorKind},
        source::Container,
    },
    formats::{
        restart_damage::faults_leave_nothing_out,
        tiff::testutil::{check_two_tile_slide, two_tile_file},
    },
};

fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// OME-XML with one `<Image>` per (name, type, SizeX, SizeY, SizeC, SizeZ, IFD).
fn ome_xml(images: &[(&str, &str, u32, u32, u32, u32, u32)]) -> String {
    let mut x = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><OME xmlns="http://www.openmicroscopy.org/Schemas/OME/2016-06" Creator="lamelle test" UUID="urn:uuid:1"><Instrument ID="Instrument:0"><Objective ID="Objective:0:0" NominalMagnification="40.0"/></Instrument>"#,
    );
    for (i, (name, typ, w, h, c, z, ifd)) in images.iter().enumerate() {
        let spp = if *c == 3 { 3 } else { 1 };
        x += &format!(
            r#"<Image ID="Image:{i}" Name="{name}"><Pixels ID="Pixels:{i}" DimensionOrder="XYCZT" Type="{typ}" SizeX="{w}" SizeY="{h}" SizeC="{c}" SizeZ="{z}" SizeT="1" PhysicalSizeX="250" PhysicalSizeXUnit="nm" PhysicalSizeY="0.25"><Channel ID="Channel:{i}:0" SamplesPerPixel="{spp}"/><TiffData IFD="{ifd}" PlaneCount="1"><UUID FileName="x.ome.tiff">urn:uuid:1</UUID></TiffData></Pixels></Image>"#
        );
    }
    x + "</OME>"
}

fn write_ome(name: &str, bytes: &[u8]) -> (std::path::PathBuf, TempDir) {
    write(&format!("{name}.ome.tif"), bytes)
}

fn open(name: &str, bytes: &[u8]) -> (crate::Result<Slide>, TempDir) {
    let (p, dir) = write_ome(name, bytes);
    (engine().open(&p), dir)
}

fn open_ok(name: &str, bytes: &[u8]) -> (Slide, TempDir) {
    let (s, dir) = open(name, bytes);
    (s.unwrap_or_else(|e| panic!("{name}: {e}")), dir)
}

fn open_err(bytes: &[u8]) -> Error {
    match open("e", bytes).0 {
        Ok(s) => panic!("opened as {}, levels {:?}", s.info().flavor, s.levels()),
        Err(e) => e,
    }
}

/// A main image of `w`x`h` with two SubIFD levels, separate planes or not.
fn pyramid(w: u32, h: u32, planar: bool) -> Dir {
    let level = |w, h, scale| Dir {
        planar,
        ..Dir::rgb(w, h, 64, scale)
    };
    Dir {
        subs: vec![level(w / 2, h / 2, 2), level(w / 4, h / 4, 4)],
        ..level(w, h, 1)
    }
}

/// Every pixel of a level region against the pattern, sampled every `scale` level-0 pixels.
fn check_region(s: &Slide, level: usize, scale: i64, (x, y, w, h): (i64, i64, u32, u32)) {
    let img = s
        .read(crate::ReadRequest::at_level(level, x, y, w, h))
        .unwrap();
    let data = img.as_bytes();
    for yy in 0..i64::from(h) {
        for xx in 0..i64::from(w) {
            assert_eq!(
                &data[((yy * i64::from(w) + xx) * 3) as usize..][..3],
                &pixel((x + xx) * scale, (y + yy) * scale),
                "level {level} pixel {},{}",
                x + xx,
                y + yy
            );
        }
    }
}

fn names(s: &Slide) -> Vec<&str> {
    s.associated().iter().map(|a| a.name.as_str()).collect()
}

fn sizes(s: &Slide) -> Vec<(u64, u64)> {
    s.levels().iter().map(|l| (l.width, l.height)).collect()
}

// --- tests/ome_tiff.rs ---

#[test]
fn separate_planes_pyramid_with_macro() {
    let xml = ome_xml(&[
        ("macro", "uint8", 40, 30, 3, 1, 0),
        ("", "uint8", 300, 200, 3, 1, 1),
    ]);
    let macro_ = Dir {
        desc: Some(xml),
        ..Dir::rgb(40, 30, 64, 3)
    };
    let (s, _d) = open_ok("planar", &tiff_dirs(&[macro_, pyramid(300, 200, true)]));
    assert_eq!(s.info().flavor, "ome-tiff");
    assert_eq!(s.info().container, Container::Tiff);
    assert_eq!(sizes(&s), [(300, 200), (150, 100), (75, 50)]);
    assert_eq!(s.levels()[2].downsample, 4.0);
    assert_eq!(s.info().mpp, Some((0.25, 0.25)));
    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "ome-tiff");
    assert_eq!(props["openslide.objective-power"], "40");
    assert_eq!(props["ome.image[1].Pixels.SizeX"], "300");
    assert_eq!(s.info().objective_power, Some(40.0));
    assert_eq!(names(&s), ["macro"]);

    check_region(&s, 0, 1, (50, 37, 250, 163));
    check_region(&s, 1, 2, (0, 0, 150, 100));
    check_region(&s, 2, 4, (10, 5, 65, 45));
    let m = s.read_associated("macro").unwrap();
    assert_eq!((m.width(), m.height()), (40, 30));
    assert_eq!(
        &m.as_bytes()[(29 * 40 + 39) * 3..][..3],
        &pixel(39 * 3, 29 * 3)
    );
}

#[test]
fn interleaved_largest_image_is_the_slide() {
    let xml = ome_xml(&[
        ("label image", "uint8", 64, 64, 3, 1, 0),
        ("small area", "uint8", 128, 128, 3, 1, 1),
        ("big area", "uint8", 256, 192, 3, 1, 2),
        // not RGB: not a candidate, not refused either since an RGB image exists
        ("fluorescence", "uint16", 256, 192, 1, 1, 3),
    ]);
    let label = Dir {
        desc: Some(xml),
        ..Dir::rgb(64, 64, 64, 1)
    };
    let grey = Dir {
        spp: 1,
        ..Dir::rgb(256, 192, 64, 1)
    };
    let dirs = [
        label,
        pyramid(128, 128, false),
        pyramid(256, 192, false),
        grey,
    ];
    let (s, _d) = open_ok("interleaved", &tiff_dirs(&dirs));
    assert_eq!(sizes(&s)[0], (256, 192));
    assert_eq!(s.levels().len(), 3);
    assert_eq!(names(&s), ["label"]);
    check_region(&s, 0, 1, (0, 0, 256, 192));
    check_region(&s, 2, 4, (0, 0, 64, 48));
}

/// Images that are not one plane of 8-bit RGB are refused, naming why (an image whose directory
/// does not exist or has another size: below).
#[rstest]
#[case::sixteen_bits("uint16", 3, 1, "pixel type uint16")]
#[case::one_channel("uint8", 1, 1, "1 channels of 1 samples")]
#[case::z_stack("uint8", 3, 5, "Z 5 x T 1 planes")]
fn not_single_plane_rgb8_is_refused(
    #[case] typ: &str,
    #[case] c: u32,
    #[case] z: u32,
    #[case] why: &str,
) {
    let xml = ome_xml(&[("", typ, 256, 192, c, z, 0)]);
    let d = Dir {
        desc: Some(xml),
        ..pyramid(256, 192, false)
    };
    let e = open_err(&tiff_dirs(&[d]));
    assert!(
        matches!(&e, Error::Unsupported { feature, .. } if feature.to_string().contains(why)),
        "{e}"
    );
}

#[test]
fn description_not_ome_xml_is_generic_tiff() {
    let d = Dir {
        desc: Some("<OME not xml".into()),
        ..pyramid(256, 192, false)
    };
    let (s, _d) = open_ok("generic", &tiff_dirs(&[d]));
    assert_eq!(s.info().flavor, "generic-tiff");
    // SubIFDs are not levels of a generic TIFF
    assert_eq!(s.levels().len(), 1);
}

/// Offset of the SubIFDs value of the first directory of a [`tiff_dirs`] file: the 4 bytes of
/// its tag 330 entry.
fn sub_ifds_field(f: &[u8]) -> usize {
    let at = u32::from_le_bytes(f[4..8].try_into().unwrap()) as usize;
    let n = u16::from_le_bytes([f[at], f[at + 1]]) as usize;
    (0..n)
        .map(|i| at + 2 + 12 * i)
        .find(|&e| u16::from_le_bytes([f[e], f[e + 1]]) == 330)
        .expect("SubIFDs entry")
}

#[test]
fn damaged_sub_ifds_fail_cleanly() {
    let xml = ome_xml(&[("", "uint8", 256, 192, 3, 1, 0)]);
    let d = Dir {
        desc: Some(xml),
        ..pyramid(256, 192, false)
    };
    let good = tiff_dirs(&[d]);
    let e = sub_ifds_field(&good);
    let value_at = u32::from_le_bytes(good[e + 8..e + 12].try_into().unwrap()) as usize;

    // a SubIFD past the end of the file
    let mut f = good.clone();
    f[value_at..value_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    let err = open_err(&f);
    assert!(err.to_string().contains("SubIFD past the end"), "{err}");
    // a huge SubIFD count
    let mut f = good.clone();
    f[e + 4..e + 8].copy_from_slice(&1_000_000u32.to_le_bytes());
    let err = open_err(&f);
    assert!(err.to_string().contains("1000000 SubIFDs"), "{err}");
    // cut in the tiles (the directories, written after them, cut off) or in the main
    // directory: the read of the directory fails, the open with it
    for cut in [good.len() / 2, good.len() - 20] {
        let err = open_err(&good[..cut]);
        assert_eq!(err.kind(), ErrorKind::BadInput, "cut at {cut}: {err}");
    }
}

// --- the OME-TIFF cases of tests/tiff_vendors.rs ---

fn one_image_xml(size: (u32, u32), ifd: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><OME xmlns="http://www.openmicroscopy.org/Schemas/OME/2016-06" UUID="urn:uuid:1"><Image ID="Image:0" Name="slide"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="{}" SizeY="{}" SizeC="3" SizeZ="1" SizeT="1"><Channel ID="Channel:0:0" SamplesPerPixel="3"/><TiffData IFD="{ifd}" PlaneCount="1"/></Pixels></Image></OME>"#,
        size.0, size.1
    )
}

/// A 64 x 48 OME-TIFF main image whose SubIFDs are `subs` (`None`: a 32 x 24 level written
/// here; `Some(u64::MAX)`: the main directory itself; `Some(at)`: that offset), its description
/// `xml`.
fn ome(xml: &str, subs: &[Option<u64>]) -> Vec<u8> {
    // the main directory's offset does not depend on the values: a first pass finds it
    let (_, main) = ome_at(xml, subs, 0);
    let (b, again) = ome_at(xml, subs, main);
    assert_eq!(again, main);
    b
}

fn ome_at(xml: &str, subs: &[Option<u64>], main_at: u64) -> (Vec<u8>, u64) {
    let mut w = W::classic();
    let level = w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y));
    let level = w.ifd(&level);
    let mut main = with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, xml));
    if !subs.is_empty() {
        let offsets: Vec<u32> = subs
            .iter()
            .map(|s| match s {
                None => level as u32,
                Some(u64::MAX) => main_at as u32,
                Some(at) => *at as u32,
            })
            .collect();
        main = with(
            main,
            Ent {
                tag: 330,
                typ: IFD,
                count: offsets.len() as u64,
                val: Val::Bytes(offsets.iter().flat_map(|o| o.to_le_bytes()).collect()),
            },
        );
    }
    let d = w.ifd(&main);
    w.set_first(d);
    (w.finish(), d)
}

/// Every pixel of a window of `level`: the pattern sampled every `scale` pixels.
fn check_window(s: &Slide, level: usize, (w, h): (u32, u32), scale: u32) {
    let img = s
        .read(crate::ReadRequest::at_level(level, 0, 0, w, h))
        .unwrap();
    for (i, got) in img.as_bytes().chunks(3).enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        assert_eq!(got, px(x * scale, y * scale), "level {level} pixel {x},{y}");
    }
}

/// SubIFDs listing the main directory itself, the same level twice, or a level larger than the
/// one before: only the levels that get smaller are kept.
#[rstest]
#[case::self_reference(vec![Some(u64::MAX), None], 2)]
#[case::twice(vec![None, None], 2)]
#[case::only_self(vec![Some(u64::MAX)], 1)]
#[case::none(vec![], 1)]
fn ome_sub_ifds_that_do_not_shrink_are_skipped(
    #[case] subs: Vec<Option<u64>>,
    #[case] levels: usize,
) {
    let (s, _dir) = open_ok("o", &ome(&one_image_xml((64, 48), "0"), &subs));
    assert_eq!(s.info().flavor, "ome-tiff");
    assert_eq!(s.levels().len(), levels);
    check_window(&s, 0, (64, 48), 1);
    if levels == 2 {
        check_window(&s, 1, (32, 24), 2);
    }
}

/// A SubIFD smaller on one side only is no level: each level is smaller than the one before on
/// both sides.
#[test]
fn a_sub_ifd_shrinking_on_one_side_is_skipped() {
    let xml = ome_xml(&[("", "uint8", 256, 192, 3, 1, 0)]);
    let d = Dir {
        desc: Some(xml),
        subs: vec![Dir::rgb(128, 192, 64, 2), Dir::rgb(64, 48, 64, 4)],
        ..Dir::rgb(256, 192, 64, 1)
    };
    let (s, _d) = open_ok("one-side", &tiff_dirs(&[d]));
    assert_eq!(sizes(&s), [(256, 192), (64, 48)]);
    check_region(&s, 1, 4, (0, 0, 64, 48));
}

/// A main image whose directory has another orientation than 1 (top-left) is refused, as
/// recorded.
#[rstest]
#[case::rotated(6)]
#[case::flipped(2)]
fn an_orientation_other_than_top_left_is_refused(#[case] orientation: u16) {
    let mut w = W::classic();
    let mut main = w.rgb_tiled(64, 48, 16, px);
    for e in [
        w.ascii(270, &one_image_xml((64, 48), "0")),
        w.short(274, orientation),
    ] {
        main = with(main, e);
    }
    let d = w.ifd(&main);
    w.set_first(d);
    let bytes = w.finish();
    let e = open_err(&bytes);
    assert!(
        matches!(&e, Error::Unsupported { feature, .. }
            if feature.to_string().contains(&format!("orientation {orientation}"))),
        "{e}"
    );
    let (p, _d) = write_ome("orientation", &bytes);
    golden_summary!("ome_tiff", &p);
    assert!(golden!("ome_tiff", &p).is_err());
}

/// A main image of 64 x 48 pixels with SubIFDs of 32 x 24 and 16 x 12, and a macro; the first
/// SubIFD, or the macro, has the `Orientation` 3 (turned by 180 degrees). It is left out: its
/// pixels would show turned against the slide.
#[rstest]
#[case::none(1, 1, &[(64, 48), (32, 24), (16, 12)], &["macro"])]
#[case::level(3, 1, &[(64, 48), (16, 12)], &["macro"])]
#[case::macro_image(1, 3, &[(64, 48), (32, 24), (16, 12)], &[])]
fn a_level_or_an_associated_image_of_another_orientation_is_left_out(
    #[case] level: u16,
    #[case] macro_: u16,
    #[case] want_sizes: &[(u64, u64)],
    #[case] want_names: &[&str],
) {
    let xml = ome_xml(&[
        ("", "uint8", 64, 48, 3, 1, 0),
        ("macro", "uint8", 40, 30, 3, 1, 1),
    ]);
    let mut w = W::classic();
    let half = w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y));
    let half = with(half, w.short(274, level));
    let half = w.ifd(&half);
    let quarter = w.rgb_tiled(16, 12, 16, |x, y| px(4 * x, 4 * y));
    let quarter = w.ifd(&quarter);
    let main = with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, &xml));
    let main = with(main, w.longs(330, &[half as u32, quarter as u32]));
    let main = w.ifd(&main);
    let overview = w.rgb_tiled(40, 30, 16, px);
    let overview = with(overview, w.short(274, macro_));
    let overview = w.ifd(&overview);
    w.chain(&[main, overview]);
    let (s, _d) = open_ok("turned", &w.finish());
    assert_eq!(sizes(&s), want_sizes);
    assert_eq!(names(&s), want_names);
}

/// `SamplesPerPixel` is optional in OME-XML: without it, the image has the samples of its
/// directory, and an RGB one opens.
#[test]
fn an_rgb_image_whose_channel_does_not_give_its_samples_opens() {
    let xml = one_image_xml((64, 48), "0").replace(" SamplesPerPixel=\"3\"", "");
    assert!(!xml.contains("SamplesPerPixel"));
    let (s, _d) = open_ok("no-samples", &ome(&xml, &[None]));
    assert_eq!(s.info().flavor, "ome-tiff");
    assert_eq!(sizes(&s), [(64, 48), (32, 24)]);
}

/// The storage failing on a SubIFD or on the macro's directory fails the open: neither is a
/// damaged image, left out.
#[test]
fn a_storage_fault_on_a_level_or_the_macro_fails_the_open() {
    let xml = ome_xml(&[
        ("macro", "uint8", 40, 30, 3, 1, 0),
        ("", "uint8", 256, 192, 3, 1, 1),
    ]);
    let macro_ = Dir {
        desc: Some(xml),
        ..Dir::rgb(40, 30, 64, 3)
    };
    let bytes = tiff_dirs(&[macro_, pyramid(256, 192, false)]);
    faults_leave_nothing_out("faults.ome.tif", bytes);
}

/// Two images of one associated name (`macro` and `overview` are both the macro): the first is
/// kept.
#[test]
fn the_first_image_of_an_associated_name_is_kept() {
    let xml = ome_xml(&[
        ("macro", "uint8", 40, 30, 3, 1, 0),
        ("", "uint8", 256, 192, 3, 1, 1),
        ("overview", "uint8", 20, 10, 3, 1, 2),
    ]);
    let first = Dir {
        desc: Some(xml),
        ..Dir::rgb(40, 30, 64, 3)
    };
    let bytes = tiff_dirs(&[first, pyramid(256, 192, false), Dir::rgb(20, 10, 64, 5)]);
    let (s, d) = open_ok("two-macros", &bytes);
    assert_eq!(names(&s), ["macro"]);
    let m = s.read_associated("macro").unwrap();
    assert_eq!((m.width(), m.height()), (40, 30));
    golden_summary!("ome_tiff", d.0.join("two-macros.ome.tif"));
    let gold = golden!("ome_tiff", d.0.join("two-macros.ome.tif")).unwrap();
    assert_eq!(names(&s), gold.associated_images());
    let o = gold.read_associated_image("macro").unwrap();
    assert_eq!((o.width, o.height), (40, 30));
}

/// OME-XML whose image is not in this file's directories, or does not match its directory.
#[rstest]
#[case::past_the_directories("5", (64, 48), "directory 5 of 1")]
#[case::other_size("0", (65, 48), "holds 64x48 pixels")]
fn ome_images_not_in_the_file_are_refused(
    #[case] ifd: &str,
    #[case] size: (u32, u32),
    #[case] want: &str,
) {
    let e = open_err(&ome(&one_image_xml(size, ifd), &[None]));
    assert!(
        matches!(&e, Error::Unsupported { feature, .. } if feature.to_string().contains(want)),
        "{e}"
    );
}

/// OME-XML with a DTD (entity expansion): not parsed, the file is a generic TIFF.
#[test]
fn ome_xml_with_entities_is_not_expanded() {
    let lol = format!(
        r#"<?xml version="1.0"?><!DOCTYPE OME [<!ENTITY a "{}"><!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;"><!ENTITY c "&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;"><!ENTITY d "&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;"><!ENTITY e "&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;"><!ENTITY f "&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;"><!ENTITY g "&f;&f;&f;&f;&f;&f;&f;&f;&f;&f;"><!ENTITY h "&g;&g;&g;&g;&g;&g;&g;&g;&g;&g;">]><OME Creator="&h;"></OME>"#,
        "x".repeat(100)
    );
    let (s, _dir) = open_ok("lol", &ome(&lol, &[None]));
    assert_eq!(s.info().flavor, "generic-tiff");
}

/// `tests/robustness.rs`: an OME description nested past the limit is refused before roxmltree
/// parses it; the description only detects OME-TIFF, so the file is a generic TIFF.
#[test]
fn deep_ome_xml_is_a_generic_tiff() {
    let xml = format!(
        "<?xml version=\"1.0\"?><OME>{}{}</OME>",
        "<a>".repeat(10_000),
        "</a>".repeat(10_000)
    );
    let (s, _dir) = open_ok("deep", &ome(&xml, &[None]));
    assert_eq!(s.info().flavor, "generic-tiff");
}

// --- a two-tile slide ---

/// The level's tile and the absent one, the data regions, a macro image, the ICC profile of
/// level 0.
#[test]
fn reads_tiles_regions_and_associated_images() {
    let xml = ome_xml(&[
        ("", "uint8", 16, 8, 3, 1, 0),
        ("macro", "uint8", 2, 2, 3, 1, 1),
    ]);
    let w = W::classic();
    let bytes = two_tile_file([9, 99, 199], vec![w.ascii(270, &xml)], vec![]);
    let (s, _dir) = open_ok("two", &bytes);
    assert_eq!(s.info().flavor, "ome-tiff");
    assert_eq!(names(&s), ["macro"]);
    check_two_tile_slide(&s, [9, 99, 199], "macro");
}

/// The pixels of separate planes and of an interleaved copy are the same, and as
/// recorded: every level, cold then warm.
#[test]
fn separate_planes_read_as_recorded() {
    for planar in [true, false] {
        let xml = ome_xml(&[("", "uint8", 300, 200, 3, 1, 0)]);
        let d = Dir {
            desc: Some(xml),
            ..pyramid(300, 200, planar)
        };
        let (p, _d) = write_ome(&format!("golden-{planar}"), &tiff_dirs(&[d]));
        let s = engine().open(&p).unwrap();
        golden_summary!("ome_tiff", &p);
        let gold = golden!("ome_tiff", &p).unwrap();
        for (level, l) in s.levels().iter().enumerate() {
            let (w, h) = (l.width as u32, l.height as u32);
            for _ in 0..2 {
                let got = s
                    .read(crate::ReadRequest::at_level(level, -5, 3, w, h))
                    .unwrap();
                let want = gold.read_region(level, -5, 3, w, h).unwrap();
                assert_eq!(
                    got.as_bytes(),
                    &want.data[..],
                    "planar {planar} level {level}"
                );
            }
        }
    }
}

#[cfg(feature = "object-store")]
#[test]
fn a_store_reads_like_a_file() {
    use std::sync::Arc;

    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    use crate::core::task::block_on;

    let xml = ome_xml(&[("", "uint8", 300, 200, 3, 1, 0)]);
    let d = Dir {
        desc: Some(xml),
        ..pyramid(300, 200, true)
    };
    let engine = engine();
    let mem = Arc::new(InMemory::new());
    block_on(mem.put(&ObjPath::from("s.ome.tif"), tiff_dirs(&[d]).into())).unwrap();
    let store: Arc<dyn ObjectStore> = mem;
    engine.remotes().with_client("mem://ome", store).unwrap();
    let s = engine
        .open(crate::Location::Url("mem://ome/s.ome.tif".into()))
        .unwrap();
    assert_eq!(s.levels().len(), 3);
    check_region(&s, 1, 2, (20, 10, 130, 90));
}

/// The OME sample `ome-tiff/Leica-1.ome.tiff` (Bio-Formats 6.0, separate RGB
/// planes, JPEG): levels from the SubIFDs, the macro image; levels, properties and the pixels of
/// a few windows as recorded.
#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn ome_tiff_leica() {
    let p = slide("ome-tiff/Leica-1.ome.tiff");
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "ome-tiff");
    assert_eq!(
        sizes(&s),
        [
            (36832, 38432),
            (9208, 9608),
            (2302, 2402),
            (576, 600),
            (144, 150)
        ]
    );
    assert_eq!(s.info().mpp, Some((0.5, 0.5)));
    assert_eq!(s.properties()["openslide.objective-power"], "20");
    let gold = golden!("ome_tiff", &p).unwrap();
    assert_eq!(s.properties(), gold.properties());
    s.read(crate::ReadRequest::at_level(0, 15360, 20480, 4096, 512))
        .unwrap();
    for (i, l) in s.levels().iter().enumerate() {
        let (x, y) = (l.width as i64 / 2, l.height as i64 / 2);
        let got = s
            .read(crate::ReadRequest::at_level(i, x, y, 300, 200))
            .unwrap();
        let want = gold.read_region(i, x, y, 300, 200).unwrap();
        assert_eq!(got.as_bytes(), &want.data[..], "level {i}");
    }
    assert_eq!(names(&s), ["macro"]);
    let m = s.read_associated("macro").unwrap();
    assert_eq!((m.width(), m.height()), (1616, 4668));
}
