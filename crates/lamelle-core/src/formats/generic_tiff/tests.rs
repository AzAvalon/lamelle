//! The generic TIFF driver, opened through the registry from files built in memory.

use std::{
    ops::Range,
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use lamelle_testkit::tiff::{Ent, Val, W};
use rstest::rstest;

use crate::{
    ByteSize, Engine, Location, ReadRequest, Slide,
    core::{
        chunk::SlideId,
        error::{Error, Limit, Result},
        geom::{Extent, Region, Size},
        io::{Access, Advice, Blob, BoxFut, Dir, Entry, MemBlob, MemDir, ProfileId, Version},
        limits::Limits,
        plan::{MetaCache, Tables},
        source::{Container, IccSource, Layout, SlideDesc},
        task::block_on,
    },
    formats::{
        open,
        restart_damage::faults_leave_nothing_out,
        tiff::{
            tag,
            testutil::{self, V},
        },
    },
};

const LONG: u16 = 4;

/// `dir` with `t` set to `v` (added when absent), or removed when `v` is `None`.
fn set(mut dir: testutil::Dir, t: u16, v: Option<V>) -> testutil::Dir {
    dir.retain(|(k, _)| *k != t);
    if let Some(v) = v {
        dir.push((t, v));
    }
    dir
}

/// A directory holding `bytes` at `slide.tif`.
fn dir_of(bytes: Vec<u8>) -> MemDir {
    MemDir::new().with("slide.tif", bytes).unwrap()
}

fn open_with(dir: &dyn Dir, path: &str, limits: &Limits) -> Result<SlideDesc> {
    block_on(open(dir, path, limits))
}

fn opened(dirs: &[testutil::Dir], extra: &[u8]) -> SlideDesc {
    let (f, _) = testutil::build(dirs, extra);
    match open_with(&dir_of(f), "slide.tif", &Limits::DEFAULT) {
        Ok(d) => d,
        Err(e) => panic!("{e}"),
    }
}

fn open_err(dirs: &[testutil::Dir], limits: &Limits) -> Error {
    let (f, _) = testutil::build(dirs, &[0u8; 64]);
    match open_with(&dir_of(f), "slide.tif", limits) {
        Ok(_) => panic!("opened"),
        Err(e) => e,
    }
}

fn extents(d: &SlideDesc) -> Vec<(u64, u64, f64, Size)> {
    d.images[0]
        .levels
        .iter()
        .map(|l| (l.extent.w, l.extent.h, l.downsample, l.tile_hint))
        .collect()
}

/// Every tiled directory is a level, largest first; properties and the ICC profile come from
/// the largest, whatever its place in the file.
#[test]
fn tiled_levels_largest_first_with_their_properties() {
    let small = testutil::tiled_rgb(16, 12, 16, 16, vec![testutil::TILE]);
    let large = testutil::tiled_rgb(32, 24, 16, 16, vec![testutil::TILE; 4]);
    let large = set(
        large,
        tag::IMAGE_DESCRIPTION,
        Some(V::Ascii("a slide".into())),
    );
    let large = set(large, tag::RESOLUTION_UNIT, Some(V::Short(vec![3])));
    let large = set(
        large,
        tag::X_RESOLUTION,
        Some(V::Rational(vec![(40_000, 1)])),
    );
    let large = set(
        large,
        tag::Y_RESOLUTION,
        Some(V::Rational(vec![(20_000, 1)])),
    );
    let large = set(large, tag::ICC_PROFILE, Some(V::Raw(7, 3, vec![1, 2, 3])));
    let small = set(
        small,
        tag::IMAGE_DESCRIPTION,
        Some(V::Ascii("small".into())),
    );
    let d = opened(&[small, large], &[0u8; 1024]);
    let s = Size { w: 16, h: 16 };
    assert_eq!(extents(&d), [(32, 24, 1.0, s), (16, 12, 2.0, s)]);
    let props: Vec<(&str, &str)> = d
        .properties
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        props,
        [
            ("openslide.comment", "a slide"),
            ("openslide.mpp-x", "0.25"),
            ("openslide.mpp-y", "0.5"),
            ("openslide.vendor", "generic-tiff"),
            ("tiff.ImageDescription", "a slide"),
        ]
    );
    assert_eq!(d.meta.container, Container::Tiff);
    assert_eq!(d.meta.vendor, None);
    assert_eq!(d.meta.flavor, "generic-tiff");
    assert_eq!(d.meta.mpp, Some((0.25, 0.5)));
    assert_eq!(d.meta.background, [255; 3]);
    assert_eq!(d.images[0].background, [255; 3]);
    assert!(matches!(&d.icc, Some(IccSource::Bytes(b)) if b.as_ref() == [1, 2, 3]));
    assert_eq!(d.profile, ProfileId::GENERIC_TIFF);
    assert_eq!(d.blobs.len(), 1);
    assert_eq!(d.identity.location, "slide.tif");
    assert!(d.associated.is_empty());
    for l in &d.images[0].levels {
        assert!(matches!(l.layout, Layout::Grid { .. }));
        assert!(l.regions.is_some());
    }
}

/// A profile stored out of line is a range of the main file: the profile's own bytes.
#[test]
fn an_icc_profile_out_of_line_is_a_range() {
    let icc: Vec<u8> = (0..100).collect();
    let d = testutil::tiled_rgb(16, 16, 16, 16, vec![testutil::TILE]);
    let d = set(d, tag::ICC_PROFILE, Some(V::Raw(7, 100, icc.clone())));
    let desc = opened(&[d], &[0u8; 256]);
    let Some(IccSource::Range { blob, range }) = &desc.icc else {
        panic!("a range");
    };
    assert_eq!(blob.0, 0);
    let got = desc.blobs[0].try_get(range.clone()).unwrap();
    assert_eq!(got.as_ref(), icc.as_slice());
}

/// The regions of a level with an absent tile are the groups of tiles held; a level holding
/// every tile is one region over all of it.
#[test]
fn data_regions_are_the_tiles_held() {
    let sparse = testutil::tiled_rgb(32, 24, 16, 16, vec![testutil::TILE; 4]);
    let sparse = set(
        sparse,
        tag::TILE_OFFSETS,
        Some(V::AtOr0(vec![Some(1), None, None, Some(2)])),
    );
    let full = testutil::tiled_rgb(16, 12, 16, 16, vec![testutil::TILE]);
    let d = opened(&[sparse, full], &[0u8; 1024]);
    let cache = MetaCache::new(1 << 20);
    let limits = Limits::DEFAULT;
    let t = Tables::new(&d.blobs, &cache, SlideId(1), &limits);
    let regions = |level: usize| {
        let r = d.images[0].levels[level].regions.as_ref().unwrap();
        match r.regions(&t) {
            Ok(r) => r,
            Err(_) => panic!("regions of level {level}"),
        }
    };
    let region = |x, y, width, height| Region {
        x,
        y,
        width,
        height,
    };
    assert_eq!(regions(0), [region(0, 0, 16, 16), region(16, 16, 16, 8)]);
    assert_eq!(regions(1), [region(0, 0, 16, 12)]);
}

/// A tile larger than `tile_bytes` is not a data region.
#[test]
fn a_tile_past_tile_bytes_is_not_a_region() {
    let d = testutil::tiled_rgb(32, 16, 16, 16, vec![testutil::TILE, testutil::TILE + 1]);
    let (f, _) = testutil::build(&[d], &[0u8; 1024]);
    let limits = Limits {
        tile_bytes: ByteSize::bytes(u64::from(testutil::TILE)),
        ..Limits::DEFAULT
    };
    let Ok(d) = open_with(&dir_of(f), "slide.tif", &limits) else {
        panic!("opened");
    };
    let cache = MetaCache::new(1 << 20);
    let t = Tables::new(&d.blobs, &cache, SlideId(1), &limits);
    let Ok(r) = d.images[0].levels[0].regions.as_ref().unwrap().regions(&t) else {
        panic!("regions");
    };
    assert_eq!(
        r,
        [Region {
            x: 0,
            y: 0,
            width: 16,
            height: 16
        }]
    );
}

/// Rows must run top to bottom, left to right, in every tiled directory.
#[test]
fn a_turned_level_is_refused() {
    let a = testutil::tiled_rgb(32, 32, 16, 16, vec![testutil::TILE; 4]);
    let b = testutil::tiled_rgb(16, 16, 16, 16, vec![testutil::TILE]);
    let b = set(b, tag::ORIENTATION, Some(V::Short(vec![3])));
    let e = open_err(&[a, b], &Limits::DEFAULT);
    assert!(
        matches!(
            e,
            Error::Unsupported {
                container: Container::Tiff,
                ..
            }
        ),
        "{e}"
    );
    assert!(e.to_string().contains("orientation 3"), "{e}");
}

/// The first tiled directory must open; a later one that does not is left out.
#[test]
fn a_bad_later_level_is_skipped_but_not_the_first() {
    let good = testutil::tiled_rgb(32, 32, 16, 16, vec![testutil::TILE; 4]);
    let bad = set(
        testutil::tiled_rgb(16, 16, 16, 16, vec![testutil::TILE]),
        tag::TILE_WIDTH,
        Some(V::Short(vec![0])),
    );
    let d = opened(&[good.clone(), bad.clone()], &[0u8; 1024]);
    assert_eq!(extents(&d).len(), 1);
    let e = open_err(&[bad, good], &Limits::DEFAULT);
    assert!(e.to_string().contains("zero tile size"), "{e}");
}

/// A stripped image of `w` x `h` in strips of `rows`, uncompressed RGB.
fn stripped(w: u32, h: u32, rows: u32) -> testutil::Dir {
    let n = h.div_ceil(rows);
    vec![
        (tag::IMAGE_WIDTH, V::Long(vec![w])),
        (tag::IMAGE_LENGTH, V::Long(vec![h])),
        (tag::BITS_PER_SAMPLE, V::Short(vec![8, 8, 8])),
        (tag::COMPRESSION, V::Short(vec![1])),
        (tag::PHOTOMETRIC, V::Short(vec![2])),
        (tag::SAMPLES_PER_PIXEL, V::Short(vec![3])),
        (tag::ROWS_PER_STRIP, V::Long(vec![rows])),
        (tag::STRIP_OFFSETS, V::At((0..n).collect())),
        (
            tag::STRIP_BYTE_COUNTS,
            V::Long(vec![w * rows * 3; n as usize]),
        ),
    ]
}

fn reduced(d: testutil::Dir) -> testutil::Dir {
    set(d, tag::NEW_SUBFILE_TYPE, Some(V::Long(vec![1])))
}

/// Without tiles: the largest stripped image, then its reduced copies of the same shape;
/// thumbnails of another shape, images not marked reduced, and larger ones are left out.
#[test]
fn stripped_levels_are_the_largest_image_and_its_reduced_copies() {
    let d = opened(
        &[
            reduced(stripped(30, 30, 30)), // another shape
            stripped(64, 48, 48),          // the main image
            stripped(16, 12, 12),          // not marked reduced
            reduced(stripped(32, 24, 24)), // a reduced copy
            reduced(stripped(17, 12, 12)), // the same shape, rounded
        ],
        &[0u8; 64],
    );
    let ex: Vec<(u64, u64)> = extents(&d).iter().map(|e| (e.0, e.1)).collect();
    assert_eq!(ex, [(64, 48), (32, 24), (17, 12)]);
    // a strip is a whole row band
    assert_eq!(extents(&d)[0].3, Size { w: 64, h: 48 });
}

/// The first of the largest stripped images on ties.
#[test]
fn the_first_largest_strip_image_wins() {
    let a = set(
        stripped(40, 10, 10),
        tag::IMAGE_DESCRIPTION,
        Some(V::Ascii("a".into())),
    );
    let b = set(
        stripped(20, 20, 20),
        tag::IMAGE_DESCRIPTION,
        Some(V::Ascii("b".into())),
    );
    let d = opened(&[a, b], &[0u8; 64]);
    assert_eq!(d.properties["openslide.comment"], "a");
}

/// Uncompressed strips are cut into parts; a compressed strip above `decode_pixels` is
/// refused.
#[test]
fn strips_are_cut_or_bounded() {
    // 2048 x 1024 in one strip: 2 Mi pixels, read in parts of 512 rows (1 Mi pixels)
    let d = opened(&[stripped(2048, 1024, 1024)], &[0u8; 64]);
    assert_eq!(extents(&d)[0].3, Size { w: 2048, h: 512 });
    let lzw = set(
        stripped(64, 48, 48),
        tag::COMPRESSION,
        Some(V::Short(vec![5])),
    );
    let limits = Limits {
        decode_pixels: 64 * 48 - 1,
        ..Limits::DEFAULT
    };
    let e = open_err(std::slice::from_ref(&lzw), &limits);
    assert!(e.to_string().contains("strips of 64x48 pixels"), "{e}");
    let limits = Limits {
        decode_pixels: 64 * 48,
        ..Limits::DEFAULT
    };
    let (f, _) = testutil::build(&[lzw], &[0u8; 64]);
    assert!(open_with(&dir_of(f), "slide.tif", &limits).is_ok());
}

/// Not a TIFF, an empty file and a missing one; a directory goes to the DICOM driver, which
/// finds no series in it.
#[test]
fn files_no_driver_knows() {
    let dir = MemDir::new()
        .with("x.bin", vec![7u8; 100])
        .unwrap()
        .with("empty", Vec::new())
        .unwrap()
        .with("series/a.dcm", vec![1u8; 10])
        .unwrap();
    for path in ["x.bin", "empty"] {
        let got = open_with(&dir, path, &Limits::DEFAULT);
        assert!(matches!(got, Err(Error::UnknownFormat { .. })), "{path}");
    }
    let got = open_with(&dir, "series", &Limits::DEFAULT).err().unwrap();
    assert!(got.to_string().contains("no DICOM pyramid level"), "{got}");
    let got = open_with(&dir, "missing.tif", &Limits::DEFAULT);
    assert!(matches!(got, Err(Error::NotFound { .. })));
}

/// An NDPI file is not a generic TIFF.
#[test]
fn ndpi_is_left_to_its_driver() {
    // header, then one directory at 16, NDPI's 8-byte next pointer and high words
    let mut f = b"II*\0".to_vec();
    f.extend_from_slice(&16u64.to_le_bytes());
    f.extend_from_slice(&[0; 4]);
    let entries: [(u16, u16, u32, u32); 3] = [
        (tag::IMAGE_WIDTH, LONG, 1, 16),
        (tag::IMAGE_LENGTH, LONG, 1, 16),
        (65420, LONG, 1, 1),
    ];
    f.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for (t, typ, count, v) in entries {
        f.extend_from_slice(&t.to_le_bytes());
        f.extend_from_slice(&typ.to_le_bytes());
        f.extend_from_slice(&count.to_le_bytes());
        f.extend_from_slice(&v.to_le_bytes());
    }
    f.extend_from_slice(&0u64.to_le_bytes());
    f.extend_from_slice(&[0; 12]);
    let got = open_with(&dir_of(f), "slide.tif", &Limits::DEFAULT);
    // the NDPI driver takes it (and finds no level), not this one
    match got {
        Err(e) => assert!(e.to_string().contains("NDPI: no pyramid level"), "{e}"),
        Ok(_) => panic!("opened"),
    }
}

/// A blob that has nothing at hand, as on a store, and records the advice it is given.
struct Remote {
    bytes: MemBlob,
    advice: Mutex<Vec<Advice>>,
    /// The ranges of every `get`.
    gets: Mutex<Vec<Range<u64>>>,
}

impl Blob for Remote {
    fn len(&self) -> u64 {
        self.bytes.len()
    }

    fn version(&self) -> Option<Version> {
        Some(Version::Tag("v1".into()))
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        self.gets.lock().unwrap().extend(ranges.iter().cloned());
        self.bytes.get(ranges, why)
    }

    fn advise(&self, advice: Advice) {
        self.advice.lock().unwrap().push(advice);
    }
}

/// A directory of one [`Remote`] file.
struct RemoteDir(Arc<Remote>);

impl Dir for RemoteDir {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
        let got: Result<Arc<dyn Blob>> = if path == "slide.tif" {
            Ok(Arc::clone(&self.0) as Arc<dyn Blob>)
        } else {
            Err(Error::not_found(path))
        };
        Box::pin(std::future::ready(got))
    }

    fn list<'a>(&'a self, _: &'a str, _: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    fn is_dir<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<bool>> {
        Box::pin(std::future::ready(Ok(false)))
    }
}

fn remote_slide() -> Arc<Remote> {
    let d = testutil::tiled_rgb(32, 24, 16, 16, vec![testutil::TILE; 4]);
    let d = set(d, tag::IMAGE_DESCRIPTION, Some(V::Ascii("x".repeat(300))));
    let (f, _) = testutil::build(&[d], &[0u8; 1024]);
    Arc::new(Remote {
        bytes: MemBlob::new(f),
        advice: Mutex::new(Vec::new()),
        gets: Mutex::new(Vec::new()),
    })
}

/// The description the probes read (the Aperio probe reads every
/// TIFF's first one) is kept for the open: a generic TIFF reads it once, not twice.
#[test]
fn the_description_is_read_once() {
    let blob = remote_slide();
    let dir = RemoteDir(Arc::clone(&blob));
    let d = open_with(&dir, "slide.tif", &Limits::DEFAULT).unwrap();
    assert_eq!(d.properties["tiff.ImageDescription"], "x".repeat(300));
    assert_eq!(d.identity.driver, "generic-tiff");
    let desc: Vec<_> = blob
        .gets
        .lock()
        .unwrap()
        .iter()
        // the description, 300 bytes and its NUL (the head and the directories are read too)
        .filter(|r| r.end - r.start == 301)
        .cloned()
        .collect();
    assert_eq!(desc.len(), 1, "{desc:?}");
}

/// Each awaited read of an open counts against `open_requests`; past it the open fails.
#[test]
fn opens_are_bounded_by_open_requests() {
    let mut needed = None;
    for max in 1..64 {
        let dir = RemoteDir(remote_slide());
        let limits = Limits {
            open_requests: max,
            ..Limits::DEFAULT
        };
        match open_with(&dir, "slide.tif", &limits) {
            Ok(_) => {
                needed = Some(max);
                break;
            }
            Err(Error::LimitExceeded {
                limit: Limit::OpenRequests,
                value,
                ..
            }) => assert_eq!(value, max + 1),
            Err(e) => panic!("{e}"),
        }
    }
    // opening the file, its head, the directory, and the description out of line at least
    let needed = needed.expect("an open within 63 requests");
    assert!(needed >= 4, "{needed}");
}

/// The slide keeps the files themselves, not the counted views of the open: its reads are
/// not open requests. The fetch profile is advised once, and the identity has the version.
#[test]
fn the_slide_keeps_its_own_blobs() {
    let blob = remote_slide();
    let dir = RemoteDir(Arc::clone(&blob));
    let Ok(d) = open_with(&dir, "slide.tif", &Limits::DEFAULT) else {
        panic!("opened");
    };
    let kept = Arc::as_ptr(&blob).cast::<()>();
    assert_eq!(Arc::as_ptr(&d.blobs[0]).cast::<()>(), kept);
    let profiles: Vec<Advice> = blob
        .advice
        .lock()
        .unwrap()
        .iter()
        .filter(|a| matches!(a, Advice::Profile(_)))
        .cloned()
        .collect();
    assert_eq!(profiles, [Advice::Profile(ProfileId::GENERIC_TIFF)]);
    assert_eq!(d.identity.versions, [Some(Version::Tag("v1".into()))]);
    assert_eq!(d.images[0].levels[0].extent, Extent { w: 32, h: 24 });
}

/// The open of a slide crosses threads.
#[test]
fn the_open_is_send() {
    fn send<T: Send>(_: &T) {}
    let dir = MemDir::new();
    let limits = Limits::DEFAULT;
    send(&open(&dir, "slide.tif", &limits));
}

/// `Metadata::bounds` comes from the four `openslide.bounds-*` properties, all of them.
#[test]
fn bounds_follow_the_properties() {
    use std::collections::BTreeMap;

    use crate::formats::bounds;
    let mut p = BTreeMap::new();
    for (k, v) in [("x", "3"), ("y", "-4"), ("width", "10"), ("height", "20")] {
        p.insert(format!("openslide.bounds-{k}"), v.to_string());
    }
    assert_eq!(
        bounds(&p),
        Some(Region {
            x: 3,
            y: -4,
            width: 10,
            height: 20
        })
    );
    p.remove("openslide.bounds-height");
    assert_eq!(bounds(&p), None);
    p.insert("openslide.bounds-height".into(), "-1".into());
    assert_eq!(bounds(&p), None);
}

/// The storage failing on a later level's directory fails the open: it is not a damaged level,
/// skipped.
#[rstest]
#[case::tiled([(16, 8), (8, 8)].map(|(w, h)| testutil::tiled_rgb(w, h, 8, 8, vec![192; w as usize / 8])))]
#[case::stripped([stripped(64, 32, 32), reduced(stripped(32, 16, 16))])]
fn a_storage_fault_on_a_level_fails_the_open(#[case] dirs: [testutil::Dir; 2]) {
    let (f, _) = testutil::build(&dirs, &[7; 8192]);
    faults_leave_nothing_out("slide.tif", f);
}

/// A 64 x 64 image of one JPEG tile, of `photometric` (`None`: no such tag), its `JPEGTables`
/// when given.
fn jpeg_slide(photometric: Option<u16>, tables: Option<&[u8]>, stream: &[u8]) -> Slide {
    let mut w = W::classic();
    let at = w.blob(stream);
    let mut e = vec![
        w.long(256, 64),
        w.long(257, 64),
        w.shorts(258, &[8, 8, 8]),
        w.short(259, 7),
        w.short(277, 3),
        w.long(322, 64),
        w.long(323, 64),
        w.offsets(324, &[at]),
        w.offsets(325, &[stream.len() as u64]),
    ];
    e.extend(photometric.map(|p| w.short(262, p)));
    e.extend(tables.map(|t| Ent {
        tag: 347,
        typ: 7,
        count: t.len() as u64,
        val: Val::Bytes(t.to_vec()),
    }));
    let d = w.ifd(&e);
    w.set_first(d);
    let engine = Engine::builder().threads(1).build().unwrap();
    engine
        .open(Location::Dir(
            Arc::new(dir_of(w.finish())),
            "slide.tif".into(),
        ))
        .unwrap()
}

const JFIF: &[u8] = b"\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00";
const ADOBE_RGB: &[u8] = b"\xff\xee\x00\x0eAdobe\x00\x64\x00\x00\x00\x00\x00";
const ADOBE_YCBCR: &[u8] = b"\xff\xee\x00\x0eAdobe\x00\x64\x00\x00\x00\x00\x01";

/// The photometric says what the components of a JPEG tile are, whatever its stream's JFIF and
/// Adobe segments say, in the tile or in the shared tables; without the tag the stream says.
#[rstest]
#[case::rgb_jfif(Some(2), JFIF, 0)]
#[case::rgb_adobe_ycbcr(Some(2), ADOBE_YCBCR, 0)]
#[case::rgb_adobe_rgb(Some(2), ADOBE_RGB, 0)]
#[case::rgb_no_marker(Some(2), &[], 0)]
#[case::ycbcr_adobe_rgb(Some(6), ADOBE_RGB, 1)]
#[case::ycbcr_jfif(Some(6), JFIF, 1)]
#[case::no_photometric_jfif(None, JFIF, 1)]
#[case::no_photometric_adobe_rgb(None, ADOBE_RGB, 0)]
fn the_photometric_decides_the_jpeg_colours(
    #[case] photometric: Option<u16>,
    #[case] marker: &[u8],
    #[case] converted: usize,
) {
    let kit = include_bytes!("../../../../lamelle-testkit/data/codec/jpeg444.bin");
    let len = u32::from_le_bytes(kit[..4].try_into().unwrap()) as usize;
    let jfif = &kit[4..4 + len];
    assert_eq!(jfif[2..4], [0xff, 0xe0]);
    // the stream without its JFIF segment
    let bare = &jfif[4 + usize::from(u16::from_be_bytes([jfif[4], jfif[5]]))..];
    let stream = |marker: &[u8]| [&[0xff, 0xd8], marker, bare].concat();
    let read = |s: &Slide, (x, y, w, h): (i64, i64, u32, u32)| {
        let r = s.read(ReadRequest::at_level(0, x, y, w, h)).unwrap();
        r.as_bytes().to_vec()
    };
    // photometric and marker agreeing: the components as they are, then converted
    let agreeing = [
        jpeg_slide(Some(2), None, &stream(ADOBE_RGB)),
        jpeg_slide(Some(6), None, &stream(JFIF)),
    ];
    let tables = [&[0xff, 0xd8], marker, &[0xff, 0xd9]].concat();
    let slides = [
        jpeg_slide(photometric, None, &stream(marker)),
        jpeg_slide(photometric, Some(&tables), &stream(&[])),
    ];
    for area in [(0, 0, 64, 64), (5, 9, 20, 13)] {
        let want = agreeing.each_ref().map(|s| read(s, area));
        assert!(want[0] != want[1], "the two differ");
        for (k, s) in slides.iter().enumerate() {
            assert!(read(s, area) == want[converted], "slide {k}, {area:?}");
        }
    }
}
