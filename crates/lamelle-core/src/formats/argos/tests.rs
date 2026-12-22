//! The ARGOS driver: Z-stacks written here (the middle plane is the slide, as in OpenSlide),
//! metadata refused or damaged, the bounds of a sparse slide; the OpenSlide test slides of this
//! machine.

use lamelle_testkit::{
    slides::{Dir, TempDir, pixel, slide, tiff_dirs},
    tiff::{Ent, W, px, with, write},
};
use rstest::rstest;

use crate::{
    api::{Engine, Slide},
    core::source::Vendor,
    formats::{
        restart_damage::faults_leave_nothing_out,
        tiff::testutil::{check_two_tile_slide, two_tile_file},
    },
};

const METADATA: u16 = 65000;

fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

fn metadata(min_z: &str, max_z: &str) -> String {
    format!(
        "<Argos.Scan.Metadata><ObjectiveMagnification>20</ObjectiveMagnification>\
         <MinZ>{min_z}</MinZ><MaxZ>{max_z}</MaxZ><ScanArea><X1>0.15</X1></ScanArea>\
         <Barcode>$123</Barcode><FocusPoints><Position X=\"1\" Y=\"2\" Z=\"-0.5\" /></FocusPoints>\
         </Argos.Scan.Metadata>"
    )
}

/// `planes` pyramids of two levels (96x64, 48x32); plane k holds the pattern sampled every k + 1
/// pixels, so that each plane reads differently. `xml` goes in the first directory.
fn stack(planes: u32, xml: Option<String>) -> Vec<u8> {
    let mut dirs = Vec::new();
    for k in 0..planes {
        dirs.push(Dir::rgb(96, 64, 32, k + 1));
        dirs.push(Dir::rgb(48, 32, 32, 2 * (k + 1)));
    }
    dirs[0].ascii = xml.into_iter().map(|x| (METADATA, x)).collect();
    tiff_dirs(&dirs)
}

fn open(name: &str, bytes: &[u8]) -> (crate::Result<Slide>, TempDir) {
    let (p, dir) = write(&format!("{name}.avs"), bytes);
    (engine().open(&p), dir)
}

fn open_ok(name: &str, bytes: &[u8]) -> (Slide, TempDir) {
    let (s, dir) = open(name, bytes);
    (s.unwrap_or_else(|e| panic!("{name}: {e}")), dir)
}

/// Every pixel of a level region against the pattern sampled every `scale` pixels.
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

#[test]
fn middle_plane_of_a_stack() {
    // planes -2..=2: the third pyramid (OpenSlide: (MaxZ - MinZ) / 2)
    let (s, _d) = open_ok("stack", &stack(5, Some(metadata("-2", "2"))));
    assert_eq!(s.info().flavor, "argos");
    assert_eq!(s.info().vendor, Some(Vendor::Argos));
    let sizes: Vec<(u64, u64, f64)> = s
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample))
        .collect();
    assert_eq!(sizes, [(96, 64, 1.0), (48, 32, 2.0)]);
    check_region(&s, 0, 3, (0, 0, 96, 64));
    check_region(&s, 1, 6, (5, 3, 40, 25));

    let props = s.properties();
    assert_eq!(props["openslide.vendor"], "argos");
    assert_eq!(props["openslide.objective-power"], "20");
    assert_eq!(props["openslide.barcode"], "$123");
    assert_eq!(props["argos.ScanArea.X1"], "0.15");
    assert_eq!(props["argos.MinZ"], "-2");
    assert_eq!(s.info().objective_power, Some(20.0));
    // elements with attributes are not properties
    assert!(!props.keys().any(|k| k.starts_with("argos.FocusPoints")));
    // every tile present: no bounds
    assert!(!props.contains_key("openslide.bounds-x"));
    assert_eq!(s.info().bounds, None);
}

#[test]
fn single_plane() {
    let (s, _d) = open_ok("single", &stack(1, Some(metadata("0", "0"))));
    assert_eq!(s.info().flavor, "argos");
    assert_eq!(s.levels().len(), 2);
    check_region(&s, 0, 1, (10, 20, 60, 40));
}

#[rstest]
// no focal plane indices
#[case::noz("<Argos.Scan.Metadata><Barcode>1</Barcode></Argos.Scan.Metadata>".to_string())]
#[case::nonint(metadata("a", "2"))]
// MaxZ below MinZ
#[case::reversed(metadata("2", "-2"))]
// the middle plane is past the planes the file holds
#[case::missing(metadata("-4", "4"))]
fn bad_planes_refused(#[case] xml: String) {
    assert!(open("bad-planes", &stack(2, Some(xml))).0.is_err());
}

#[rstest]
#[case::none(None)]
#[case::other(Some("<Other><MinZ>0</MinZ></Other>".to_string()))]
#[case::broken(Some("<Argos.Scan.Metadata><MinZ>".to_string()))]
fn other_metadata_is_generic_tiff(#[case] xml: Option<String>) {
    let (s, _d) = open_ok("other", &stack(1, xml));
    assert_eq!(s.info().flavor, "generic-tiff");
}

/// The storage failing on the macro's directory fails the open: it is not a damaged image, left
/// out.
#[test]
fn a_storage_fault_on_an_associated_image_fails_the_open() {
    let w = W::classic();
    let xml = "<Argos.Scan.Metadata><MinZ>0</MinZ><MaxZ>0</MaxZ></Argos.Scan.Metadata>";
    let bytes = two_tile_file([9, 99, 199], vec![w.ascii(METADATA, xml)], vec![]);
    faults_leave_nothing_out("argos.avs", bytes);
}

/// The level's tile and the absent one, the data regions, the last directory as the macro, the
/// ICC profile of level 0; the bounds of the tiles held (one of two).
#[test]
fn reads_tiles_regions_and_associated_images() {
    let w = W::classic();
    let xml = "<Argos.Scan.Metadata><MinZ>0</MinZ><MaxZ>0</MaxZ></Argos.Scan.Metadata>";
    let bytes = two_tile_file([9, 99, 199], vec![w.ascii(METADATA, xml)], vec![]);
    let (s, _dir) = open_ok("two", &bytes);
    assert_eq!(s.info().flavor, "argos");
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["macro"]);
    check_two_tile_slide(&s, [9, 99, 199], "macro");
    let p = s.properties();
    let b: Vec<&str> = ["x", "y", "width", "height"]
        .iter()
        .map(|k| p[&format!("openslide.bounds-{k}")].as_str())
        .collect();
    assert_eq!(b, ["0", "0", "8", "8"]);
    let r = s.info().bounds.unwrap();
    assert_eq!((r.x, r.y, r.width, r.height), (0, 0, 8, 8));
}

/// A level of `w`x`h` pixels in 16-pixel tiles, pixel (x, y) = `px(x * scale, y * scale)`, with
/// only the tiles `held(column, row)` written (the others: offset and length 0).
fn sparse_level(
    wr: &mut W,
    (w, h): (u32, u32),
    scale: u32,
    held: impl Fn(u32, u32) -> bool,
) -> Vec<Ent> {
    let t = 16;
    let (mut offs, mut counts) = (Vec::new(), Vec::new());
    for r in 0..h.div_ceil(t) {
        for c in 0..w.div_ceil(t) {
            if !held(c, r) {
                offs.push(0);
                counts.push(0);
                continue;
            }
            let mut d = Vec::with_capacity((t * t * 3) as usize);
            for y in 0..t {
                for x in 0..t {
                    d.extend_from_slice(&px((c * t + x) * scale, (r * t + y) * scale));
                }
            }
            offs.push(wr.blob(&d));
            counts.push(d.len() as u64);
        }
    }
    let mut e = wr.rgb_tags(w, h);
    e.extend([
        wr.long(322, t),
        wr.long(323, t),
        wr.offsets(324, &offs),
        wr.offsets(325, &counts),
    ]);
    e
}

/// A stripped `w`x`h` RGB image of one strip, every byte `v`.
fn stripped(wr: &mut W, (w, h): (u32, u32), v: u8) -> Vec<Ent> {
    let data = vec![v; (w * h * 3) as usize];
    let at = wr.blob(&data);
    let mut e = wr.rgb_tags(w, h);
    for t in [wr.long(273, at as u32), wr.long(279, data.len() as u32)] {
        e = with(e, t);
    }
    e
}

/// The directories `dirs`, chained, the ARGOS metadata of one plane in the first.
fn chained(mut wr: W, mut dirs: Vec<Vec<Ent>>) -> Vec<u8> {
    let xml = "<Argos.Scan.Metadata><MinZ>0</MinZ><MaxZ>0</MaxZ></Argos.Scan.Metadata>";
    dirs[0] = with(std::mem::take(&mut dirs[0]), wr.ascii(METADATA, xml));
    let at: Vec<u64> = dirs.iter().map(|d| wr.ifd(d)).collect();
    wr.chain(&at);
    wr.finish()
}

/// A first directory that is not tiled is not ARGOS's, whatever its metadata.
#[test]
fn a_stripped_first_directory_is_not_argos() {
    let mut wr = W::classic();
    let first = stripped(&mut wr, (4, 3), 7);
    let (s, _d) = open_ok("strips", &chained(wr, vec![first]));
    assert_eq!(s.info().flavor, "generic-tiff");
}

/// The last two stripped directories are the thumbnail, then the macro; a stripped directory
/// before them is no image. As recorded.
#[test]
fn the_last_two_stripped_directories_are_thumbnail_and_macro() {
    let mut wr = W::classic();
    let dirs = vec![
        sparse_level(&mut wr, (64, 48), 1, |_, _| true),
        sparse_level(&mut wr, (32, 24), 2, |_, _| true),
        stripped(&mut wr, (5, 5), 1),
        stripped(&mut wr, (6, 4), 2),
        stripped(&mut wr, (4, 2), 3),
    ];
    let (s, d) = open_ok("assoc", &chained(wr, dirs));
    assert_eq!(s.levels().len(), 2);
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["thumbnail", "macro"]);
    for (name, size, v) in [("thumbnail", (6, 4), 2), ("macro", (4, 2), 3)] {
        let a = s.read_associated(name).unwrap();
        assert_eq!((a.width(), a.height()), size, "{name}");
        assert!(a.as_bytes().iter().all(|&b| b == v), "{name}");
    }
    golden_summary!("argos", d.0.join("assoc.avs"));
    let gold = golden!("argos", d.0.join("assoc.avs")).unwrap();
    assert_eq!(names, gold.associated_images());
}

/// A sparse plane of two levels: the bounds are those of the tiles level 0 holds (two tiles at
/// 16,16 here), not of level 1 (one tile at 0,0); the same properties as recorded.
#[test]
fn bounds_come_from_level_0() {
    let mut wr = W::classic();
    let dirs = vec![
        sparse_level(&mut wr, (64, 64), 1, |c, r| r == 1 && (c == 1 || c == 2)),
        sparse_level(&mut wr, (32, 32), 2, |c, r| (c, r) == (0, 0)),
    ];
    let (s, d) = open_ok("sparse", &chained(wr, dirs));
    assert_eq!(s.levels().len(), 2);
    let r = s.info().bounds.unwrap();
    assert_eq!((r.x, r.y, r.width, r.height), (16, 16, 32, 16));
    let p = s.properties();
    assert_eq!(p["openslide.bounds-x"], "16");
    assert_eq!(p["openslide.bounds-height"], "16");
    let img = s
        .read(crate::ReadRequest::at_level(0, 16, 16, 32, 16))
        .unwrap();
    for (i, got) in img.as_bytes().chunks(3).enumerate() {
        let (x, y) = (16 + i as u32 % 32, 16 + i as u32 / 32);
        assert_eq!(got, px(x, y), "pixel {x},{y}");
    }
    golden_summary!("argos", d.0.join("sparse.avs"));
    let gold = golden!("argos", d.0.join("sparse.avs")).unwrap();
    assert_eq!(s.properties(), gold.properties());
}

/// Planes of one level each, all as wide: a directory as wide as the one before starts the next
/// plane, so the middle one (MaxZ 2: the second) is read.
#[rstest]
#[case::first("0", 1)]
#[case::second("2", 2)]
fn a_directory_as_wide_as_the_one_before_starts_a_plane(#[case] max_z: &str, #[case] scale: i64) {
    let mut dirs: Vec<Dir> = (1..=3).map(|k| Dir::rgb(96, 64, 32, k)).collect();
    dirs[0].ascii = vec![(METADATA, metadata("0", max_z))];
    let (s, _d) = open_ok("flat", &tiff_dirs(&dirs));
    assert_eq!(s.info().flavor, "argos");
    let sizes: Vec<(u64, u64)> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(sizes, [(96, 64)]);
    check_region(&s, 0, scale, (0, 0, 96, 64));
}

/// `Argos-1.avs` and `Argos-1-Stacked.avs` (five planes, MinZ -2 to MaxZ 2): the same geometry,
/// sparse (most tiles absent), thumbnail and macro; levels, properties and the pixels of a few
/// windows as recorded.
#[rstest]
#[case::single("argos/Argos-1.avs", ("0", "0"))]
#[case::stacked("argos/Argos-1-Stacked.avs", ("-2", "2"))]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn openslide_samples(#[case] rel: &str, #[case] planes: (&str, &str)) {
    let p = slide(rel);
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, "argos", "{rel}");
    let sizes: Vec<(u64, u64)> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(
        sizes,
        [
            (130546, 57440),
            (65273, 28720),
            (32636, 14360),
            (16318, 7180),
            (8159, 3590),
            (4079, 1795),
            (2039, 897),
            (1019, 448)
        ],
        "{rel}"
    );
    assert!((s.levels()[2].downsample - 4.000030641009928).abs() < 1e-12);
    let (mx, my) = s.info().mpp.unwrap();
    assert!(
        (mx - 0.383004101093).abs() < 1e-9 && mx == my,
        "{rel} mpp {mx}"
    );
    let props = s.properties();
    for (k, v) in [
        ("openslide.vendor", "argos"),
        ("openslide.objective-power", "20"),
        ("openslide.barcode", "$63844615"),
        ("openslide.bounds-x", "25600"),
        ("openslide.bounds-y", "5632"),
        ("openslide.bounds-width", "98816"),
        ("openslide.bounds-height", "41472"),
        ("argos.ObjectiveName", "Olympus UPlanXApo 20x"),
        ("argos.ScanArea.Y2", "2.35"),
        ("argos.MinZ", planes.0),
        ("argos.MaxZ", planes.1),
    ] {
        assert_eq!(props.get(k).map(String::as_str), Some(v), "{rel} {k}");
    }
    let gold = golden!("argos", &p).unwrap();
    assert_eq!(s.properties(), gold.properties(), "{rel}");
    // tissue at the centre, a missing tile (background) at the corner
    let img = s
        .read(crate::ReadRequest::at_level(0, 65123, 28619, 301, 203))
        .unwrap();
    assert!(
        img.as_bytes().iter().filter(|&&v| v < 230).count() > 5000,
        "{rel}"
    );
    let want = gold.read_region(0, 65123, 28619, 301, 203).unwrap();
    assert_eq!(img.as_bytes(), &want.data[..], "{rel}");
    let img = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 301, 203))
        .unwrap();
    assert!(img.as_bytes().iter().all(|&v| v == 255), "{rel}");
    assert!(!s.data_regions(0).unwrap().is_empty());
    for (i, l) in s.levels().iter().enumerate().skip(1) {
        s.read(crate::ReadRequest::at_level(
            i,
            l.width as i64 / 2,
            l.height as i64 / 2,
            300,
            200,
        ))
        .unwrap();
    }
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["thumbnail", "macro"], "{rel}");
    for (name, size) in [("thumbnail", (3180, 1399)), ("macro", (1489, 508))] {
        let a = s.read_associated(name).unwrap();
        assert_eq!((a.width(), a.height()), size, "{rel} {name}");
    }
}
