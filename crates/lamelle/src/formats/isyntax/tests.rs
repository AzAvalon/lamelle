//! A tiny iSyntax file ([`tiny`]) opened through the registry and read through the engine, its
//! answers checked by hand and against the golden tables (recorded on the same bytes).

use crate::formats::stored::{Stored, StoredPixels};
use std::{ops::Range, path::PathBuf, sync::Arc};

use bytes::Bytes;
use lamelle_testkit::slides::TempDir;

use crate::{
    api::{Engine, Location, Slide},
    codecs::{CodecOptions, JpegChoice},
    core::{
        error::{CodecName, Error, ErrorKind, Limit, Result},
        geom::{Extent, Rect as Px, Region, Size},
        io::{Access, Blob, BoxFut, MemBlob, MemDir, Version},
        limits::Limits,
        pixel::PixelFormat,
        source::{BlobId, Container, Layout, SlideDesc, Synthesize, Vendor},
        task::block_on,
    },
    formats,
};

use super::{
    pyramid::{IsyntaxLevel, MAX_CODEBLOCK},
    testutil::{JPEG, Tiny, enc, tiny},
};

/// `bytes` written to `slide.isyntax` in a directory of its own, removed when dropped.
fn scratch(name: &str, bytes: &[u8]) -> (PathBuf, TempDir) {
    let dir = TempDir::new(&format!("isyntax-{name}"));
    let path = dir.0.join("slide.isyntax");
    std::fs::write(&path, bytes).unwrap();
    (path, dir)
}

/// `bytes` opened as recorded, from a file (kept while the directory lives).
fn golden(name: &str, bytes: &[u8]) -> (Stored, TempDir) {
    let (path, dir) = scratch(name, bytes);
    golden_summary!("isyntax", &path);
    (golden!("isyntax", &path).unwrap(), dir)
}

/// `bytes` opened through the registry.
fn desc(bytes: Vec<u8>, limits: &Limits) -> Result<SlideDesc> {
    let dir = MemDir::new().with("slide.isyntax", bytes).unwrap();
    block_on(formats::open(&dir, "slide.isyntax", limits))
}

fn engine(limits: Limits) -> Engine {
    Engine::builder()
        .threads(2)
        .limits(limits)
        .codecs(golden_codecs())
        .build()
        .unwrap()
}

/// The JPEG back-end the label and macro were recorded with in this build:
/// libjpeg-turbo when the feature `turbojpeg` is on (its default then), zune-jpeg otherwise.
pub(super) fn golden_codecs() -> CodecOptions {
    if cfg!(feature = "turbojpeg") {
        CodecOptions::default().jpeg(JpegChoice::Turbo)
    } else {
        CodecOptions::default()
    }
}

/// `bytes` opened by an engine of its own: blobs without a version share their tiles inside an
/// engine, and each test wants its reads cold.
fn open_with(bytes: Vec<u8>, limits: Limits) -> Result<Slide> {
    let blob: Arc<dyn Blob> = Arc::new(MemBlob::new(bytes));
    engine(limits).open(Location::Blob(blob))
}

fn open(bytes: Vec<u8>) -> Slide {
    open_with(bytes, Limits::DEFAULT).unwrap()
}

/// How a read goes through the engine.
#[derive(Clone, Copy, Debug)]
enum How {
    Blocking,
    Async,
}

fn read(s: &Slide, how: How, level: usize, r: (i64, i64, u32, u32), rgba: bool) -> Vec<u8> {
    let format = if rgba {
        PixelFormat::Rgba8
    } else {
        PixelFormat::Rgb8
    };
    let req = Region::level(level, r.0, r.1, r.2, r.3).format(format);
    let img = match how {
        How::Blocking => s.read(req),
        How::Async => block_on(s.read_async(req)),
    };
    img.unwrap().into_bytes()
}

/// The reads of the tests, per level: inside a tile, across tiles, over the hole of level 0 and
/// inside it, over the two 1,024-pixel chunks of a wide read, at and past the edges, outside.
const READS: [(usize, (i64, i64, u32, u32)); 16] = [
    (0, (300, 150, 40, 30)),
    (0, (200, 200, 120, 80)),
    (0, (480, 50, 120, 100)),
    (0, (600, 100, 16, 16)),
    (0, (40, 10, 1040, 20)),
    (0, (0, 0, 1082, 282)),
    (0, (1000, 240, 82, 42)),
    (0, (1070, 270, 30, 30)),
    (0, (-50, -50, 70, 60)),
    (0, (1100, 0, 10, 10)),
    (1, (0, 0, 539, 139)),
    (1, (500, 100, 30, 30)),
    (1, (530, 130, 20, 20)),
    (1, (-10, 0, 20, 20)),
    (1, (600, 200, 4, 4)),
    (0, (1, 1, 1, 1)),
];

/// The levels, properties and metadata of the registry's open, as the header says.
#[test]
fn tiny_opens_through_the_registry() {
    let d = desc(tiny().bytes(), &Limits::DEFAULT).unwrap();
    assert_eq!(d.meta.container, Container::Isyntax);
    assert_eq!(d.meta.vendor, Some(Vendor::Philips));
    assert_eq!(d.meta.flavor, "philips");
    assert!(d.icc.is_none());
    assert_eq!(d.images.len(), 1);
    let levels: Vec<(Extent, f64, Size)> = d.images[0]
        .levels
        .iter()
        .map(|l| (l.extent, l.downsample, l.tile_hint))
        .collect();
    let tile = Size { w: 256, h: 256 };
    assert_eq!(
        levels,
        [
            (Extent { w: 1082, h: 282 }, 1.0, tile),
            (Extent { w: 539, h: 139 }, 2.0, tile)
        ]
    );
    for l in &d.images[0].levels {
        assert!(matches!(l.layout, Layout::Derived(_)));
        assert!(l.regions.is_some(), "envelopes from the tiles");
        // one decoder per band and colour mask
        assert_eq!(l.codecs.len(), 16);
    }
    let names: Vec<&str> = d.associated.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["label", "macro"]);
    for a in &d.associated {
        assert_eq!(a.source.extent, Extent { w: 24, h: 16 });
    }
    let props: Vec<(&str, &str)> = d
        .properties
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        props,
        [
            ("openslide.mpp-x", "0.25"),
            ("openslide.mpp-y", "0.25"),
            ("openslide.vendor", "philips"),
            ("philips.DICOM_MANUFACTURER", "PHILIPS"),
            ("philips.PIM_DP_UFS_INTERFACE_VERSION", "5.0"),
        ]
    );
    let mpp = d.meta.mpp.expect("mpp");
    assert_eq!(mpp, (0.25, 0.25));
}

/// The facade's levels, properties, associated images and data regions, against the recorded
/// answers.
#[test]
fn tiny_metadata_matches_the_golden_answers() {
    let bytes = tiny().bytes();
    let (gold, _dir) = golden("metadata", &bytes);
    let opened = open(bytes);
    let gold_levels: Vec<_> = gold
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
        .collect();
    let levels: Vec<_> = opened
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
        .collect();
    assert_eq!(levels, gold_levels);
    assert_eq!(opened.properties(), gold.properties());
    let names: Vec<String> = opened.associated().iter().map(|a| a.name.clone()).collect();
    assert_eq!(names, gold.associated_images());
    for a in opened.associated() {
        assert_eq!((a.width, a.height), (24, 16));
        let o = gold.read_associated_image(&a.name).unwrap();
        let n = opened.read_associated(&a.name).unwrap();
        assert_eq!((n.width(), n.height()), (o.width, o.height));
        assert_eq!(n.as_bytes(), o.data.as_slice(), "{}", a.name);
        let n = block_on(opened.read_associated_async(&a.name)).unwrap();
        assert_eq!(n.as_bytes(), o.data.as_slice(), "{} async", a.name);
    }
    for level in 0..2 {
        let o: Vec<(i64, i64, u64, u64)> = gold
            .data_regions(level)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        let n: Vec<(i64, i64, u64, u64)> = opened
            .data_regions(level)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        assert_eq!(n, o, "level {level}");
        let n_async: Vec<(i64, i64, u64, u64)> = block_on(opened.data_regions_async(level))
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        assert_eq!(n_async, o, "level {level} async");
    }
    // the box of the tiles of level 0, eroded at level 1 like its valid range
    assert_eq!(
        opened.data_regions(0).unwrap(),
        [Region {
            x: 0,
            y: 0,
            width: 1082,
            height: 282
        }]
    );
    assert_eq!(
        opened.data_regions(1).unwrap(),
        [Region {
            x: 0,
            y: 0,
            width: 539,
            height: 139
        }]
    );
}

/// Every read of [`READS`], blocking and async, RGB and RGBA, cold (an engine each), as
/// recorded.
#[test]
fn tiny_reads_match_the_golden_answers() {
    let bytes = tiny().bytes();
    let (gold, _dir) = golden("reads", &bytes);
    let mut bad = Vec::new();
    for how in [How::Blocking, How::Async] {
        for rgba in [false, true] {
            let opened = open(bytes.clone());
            for &(level, r) in &READS {
                let format = if rgba {
                    StoredPixels::Rgba8
                } else {
                    StoredPixels::Rgb8
                };
                let o = gold
                    .read_region_as(level, r.0, r.1, r.2, r.3, format)
                    .unwrap();
                let n = read(&opened, how, level, r, rgba);
                if n != o.data {
                    bad.push(format!("{how:?} rgba {rgba} level {level} {r:?}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Tiles of scale 0 whose parent tile of scale 1 is absent: their LL is the SDK's dummy
/// (255, 0, 0), not the samples of the scale above (`pyramid.rs`, `dummy`). [`tiny`] without
/// its scale-1 tile 1, the parent of the scale-0 tiles 2 and 3 (tile (2, 0) is the hole): the
/// reads of [`READS`] are as recorded. Inside, the two
/// differ only where the synthesis of scale 1 blends the present tile 0 into its absent
/// neighbour; with the parent's samples as LL the step from black to white at the left
/// edge of the orphans is two pixels wider.
#[test]
fn tiles_without_a_parent_match_the_golden_answers() {
    let mut t = tiny();
    t.tiles.retain(|t| (t.scale, t.x) != (1, 1));
    let bytes = t.bytes();
    let (gold, _dir) = golden("orphans", &bytes);
    let mut bad = Vec::new();
    for how in [How::Blocking, How::Async] {
        for rgba in [false, true] {
            let opened = open(bytes.clone());
            for &(level, r) in &READS {
                let format = if rgba {
                    StoredPixels::Rgba8
                } else {
                    StoredPixels::Rgb8
                };
                let o = gold
                    .read_region_as(level, r.0, r.1, r.2, r.3, format)
                    .unwrap();
                if read(&opened, how, level, r, rgba) != o.data {
                    bad.push(format!("{how:?} rgba {rgba} level {level} {r:?}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    // by hand, row 270: black in scale-0 tile 1 (its parent there), one grey pixel at the edge of
    // the orphan (2, 1) (from pixel 503), then white (Y 255); with the parent's samples as LL,
    // black up to 505, then 0x3f, 0x7f, 0xbf
    let s = open(bytes);
    let row = read(&s, How::Blocking, 0, (500, 270, 8, 1), false);
    let grey: Vec<u8> = row.chunks(3).map(|p| p[0]).collect();
    assert_eq!(grey, [0, 0, 0, 0, 0x7f, 255, 255, 255]);
}

/// Scale-1 tile 2 keeps its H codeblocks but has no LL codeblock: its LL unit has no bytes to
/// fetch, and every piece of level 0 under it reads that unit. The unit decodes as the SDK's (255,
/// 0, 0) per colour, as recorded. Were the unit never fetched, it would never be decoded: its claim
/// would stay open, and the second piece of a read would wait on it forever (the fuzz finding
/// `isyntax-timeout`). Each read runs on a thread of its own with a deadline, so a hang fails the
/// test.
#[test]
fn a_tile_without_codeblocks_of_a_band_matches_the_golden_answers() {
    let mut t = tiny();
    for tile in &mut t.tiles {
        if (tile.scale, tile.x) == (1, 2) {
            tile.ll = 0;
        }
    }
    let bytes = t.bytes();
    let (gold, _dir) = golden("no-ll", &bytes);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut got = Vec::new();
        for how in [How::Blocking, How::Async] {
            for rgba in [false, true] {
                let opened = open(bytes.clone());
                for &(level, r) in &READS {
                    got.push((how, rgba, level, r, read(&opened, how, level, r, rgba)));
                }
            }
        }
        tx.send(got).unwrap();
    });
    let got = rx
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("every read ends, none fails");
    let mut bad = Vec::new();
    for (how, rgba, level, r, new) in got {
        let format = if rgba {
            StoredPixels::Rgba8
        } else {
            StoredPixels::Rgb8
        };
        let o = gold
            .read_region_as(level, r.0, r.1, r.2, r.3, format)
            .unwrap();
        if new != o.data {
            bad.push(format!("{how:?} rgba {rgba} level {level} {r:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The pixels the codeblocks give, by hand: black where every codeblock decodes to zeros,
/// white where the top LL of colour 0 is missing (Y 255), the background (transparent in RGBA)
/// where level 0 has no tile, and outside the level.
#[test]
fn tiny_pixels_by_hand() {
    let s = open(tiny().bytes());
    for how in [How::Blocking, How::Async] {
        let at = |level, x, y| read(&s, how, level, (x, y, 1, 1), true);
        // a tile of level 0 inside, its scale-1 parent whole
        assert_eq!(at(0, 300, 150), [0, 0, 0, 255]);
        assert_eq!(at(0, 100, 250), [0, 0, 0, 255]);
        // level 0 tile (2, 0) is absent (grid 512..768: pixels 503..759)
        assert_eq!(at(0, 600, 100), [0, 0, 0, 0]);
        assert_eq!(at(0, 520, 20), [0, 0, 0, 0]);
        // tile (2, 1) of level 0 is there, below the hole
        assert_eq!(at(0, 600, 270), [0, 0, 0, 255]);
        // under scale-1 tile 2 (no LL of colour 0): white, at both levels
        assert_eq!(at(0, 1060, 100), [255, 255, 255, 255]);
        assert_eq!(at(1, 520, 50), [255, 255, 255, 255]);
        assert_eq!(at(1, 400, 50), [0, 0, 0, 255]);
        // outside the levels
        assert_eq!(at(0, 1082, 0), [0, 0, 0, 0]);
        assert_eq!(at(1, 0, 139), [0, 0, 0, 0]);
        assert_eq!(at(0, -1, -1), [0, 0, 0, 0]);
        // RGB: the background is white
        assert_eq!(read(&s, how, 0, (600, 100, 1, 1), false), [255, 255, 255]);
        assert_eq!(read(&s, how, 0, (300, 150, 1, 1), false), [0, 0, 0]);
    }
    // a read across the hole: black, transparent in the hole, black again
    let row = read(&s, How::Blocking, 0, (400, 100, 400, 1), true);
    let alpha: Vec<u8> = row.chunks(4).map(|p| p[3]).collect();
    let (hole_from, hole_to) = (512 - 9 - 400, 768 - 9 - 400);
    assert!(alpha[..hole_from].iter().all(|&a| a == 255));
    assert!(alpha[hole_from..hole_to].iter().all(|&a| a == 0));
    assert!(alpha[hole_to..].iter().all(|&a| a == 255));
}

/// The level of [`tiny`] synthesized by the driver, `s` its scale, and a codeblock limit.
fn level(t: &Tiny, s: u32, max_codeblock: u64) -> IsyntaxLevel {
    let header = block_on(super::header::parse(&MemBlob::new(t.bytes()))).unwrap();
    IsyntaxLevel {
        header: Arc::new(header),
        s,
        blob: BlobId(0),
        max_codeblock,
    }
}

fn px(x: i64, y: i64, w: u32, h: u32) -> Px {
    Px { x, y, w, h }
}

/// A read is cut into chunks of 1,024 samples from its origin; a chunk with an absent tile is
/// cut into one piece per tile it holds; chunks without a tile and pixels past the level give
/// none.
#[test]
fn pieces_of_a_read() {
    let l = level(&tiny(), 0, MAX_CODEBLOCK);
    let pieces = |r: Px| {
        let mut out = Vec::new();
        l.pieces(r, &mut out);
        out
    };
    // level 0 is offset 9 into the grid: tile columns start at -9, 247, 503, 759, 1015
    let mut want = Vec::new();
    for (y, h) in [(0, 247), (247, 35)] {
        for (x, w) in [(0, 247), (247, 256), (503, 256), (759, 256), (1015, 9)] {
            // the hole: tile (2, 0)
            if (x, y) != (503, 0) {
                want.push(px(x, y, w, h));
            }
        }
    }
    // the second chunk: all of its tiles there, one piece
    want.push(px(1024, 0, 58, 282));
    assert_eq!(pieces(px(0, 0, 1082, 282)), want);
    // past the level: clipped to it
    assert_eq!(pieces(px(-100, -100, 4000, 4000)), {
        let mut w = Vec::new();
        for (y, h) in [(0, 247), (247, 35)] {
            for (x, ww) in [(0, 247), (247, 256), (503, 256), (759, 256), (1015, 9)] {
                if (x, y) != (503, 0) {
                    w.push(px(x, y, ww, h));
                }
            }
        }
        w.push(px(1024, 0, 58, 282));
        w
    });
    // a chunk without the hole: one piece, whatever the tiles it crosses
    assert_eq!(pieces(px(100, 100, 300, 150)), [px(100, 100, 300, 150)]);
    assert_eq!(pieces(px(700, 260, 200, 22)), [px(700, 260, 200, 22)]);
    // inside the hole only: nothing to synthesize
    assert_eq!(pieces(px(510, 10, 200, 200)), []);
    // a chunk across the hole: the tiles' parts
    assert_eq!(
        pieces(px(400, 100, 400, 100)),
        [px(400, 100, 103, 100), px(759, 100, 41, 100)]
    );
    // outside the level, or empty
    assert_eq!(pieces(px(1082, 0, 10, 10)), []);
    assert_eq!(pieces(px(-20, -20, 20, 20)), []);
    assert_eq!(pieces(px(5, 5, 0, 5)), []);
    // level 1: every tile there, one chunk
    let l1 = level(&tiny(), 1, MAX_CODEBLOCK);
    let mut out = Vec::new();
    l1.pieces(px(0, 0, 539, 139), &mut out);
    assert_eq!(out, [px(0, 0, 539, 139)]);
}

/// A codeblock larger than the slide's `tile_bytes` (or than 64 MiB) is refused before it is
/// fetched; at the limit it is read.
#[test]
fn codeblocks_over_the_limit_are_refused() {
    let small = Limits {
        tile_bytes: 7,
        ..Limits::DEFAULT
    };
    let s = open_with(tiny().bytes(), small).unwrap();
    let e = s.read(Region::level(0, 300, 150, 4, 4)).unwrap_err();
    assert!(
        e.to_string().contains("iSyntax: codeblock of 8 bytes"),
        "{e}"
    );
    let e = block_on(s.read_async(Region::level(1, 0, 0, 4, 4))).unwrap_err();
    assert!(
        e.to_string().contains("iSyntax: codeblock of 8 bytes"),
        "{e}"
    );
    // codeblocks at the limit pass the driver; the executor then holds the unit (three of them)
    // to `tile_bytes`
    let at = Limits {
        tile_bytes: 8,
        ..Limits::DEFAULT
    };
    let s = open_with(tiny().bytes(), at).unwrap();
    let e = s.read(Region::level(0, 300, 150, 1, 1)).unwrap_err();
    assert!(
        matches!(
            e,
            Error::LimitExceeded {
                limit: Limit::TileBytes,
                value: 24,
                max: 8
            }
        ),
        "{e:?}"
    );
    let unit = Limits {
        tile_bytes: 24,
        ..Limits::DEFAULT
    };
    let s = open_with(tiny().bytes(), unit).unwrap();
    assert_eq!(
        s.read(Region::level(0, 300, 150, 1, 1)).unwrap().as_bytes(),
        [0, 0, 0]
    );
    // a codeblock of 64 MiB + 1 declared by the table: refused whatever `tile_bytes` allows
    let big = Tiny {
        cb: u32::try_from(MAX_CODEBLOCK).unwrap() + 1,
        ..tiny()
    };
    let s = open_with(big.bytes(), Limits::DEFAULT).unwrap();
    let e = s.read(Region::level(0, 300, 150, 4, 4)).unwrap_err();
    assert!(
        e.to_string().contains(&format!(
            "iSyntax: codeblock of {} bytes",
            MAX_CODEBLOCK + 1
        )),
        "{e}"
    );
    // the open does not look at the codeblocks
    assert_eq!(s.levels().len(), 2);
}

/// The label and macro text, kept from the header read for the life of the slide,
/// is charged to `tile_table_bytes` at open: one byte under the two texts fails the open.
#[test]
fn kept_label_and_macro_text_is_charged_to_the_tables() {
    let kept = 2 * enc(JPEG).len() as u64;
    let under = Limits {
        tile_table_bytes: kept - 1,
        ..Limits::DEFAULT
    };
    let Err(e) = open_with(tiny().bytes(), under) else {
        panic!("the open passed");
    };
    assert!(
        matches!(
            e,
            Error::LimitExceeded {
                limit: Limit::TileTableBytes,
                value,
                ..
            } if value == kept
        ),
        "{e:?}"
    );
    let at = Limits {
        tile_table_bytes: kept,
        ..Limits::DEFAULT
    };
    let s = open_with(tiny().bytes(), at).unwrap();
    assert_eq!(s.read_associated("label").unwrap().width(), 24);
}

/// A damaged label or macro (bad base64, not a JPEG) leaves the slide readable: it is listed
/// with a size of 0, and reading it fails.
#[test]
fn a_damaged_label_leaves_the_slide_readable() {
    for label in [
        "QQ==QUJD".to_string(),
        enc(b"not a JPEG at all"),
        enc(&[0xff, 0xd8]),
    ] {
        let t = Tiny {
            label: Some(label),
            ..tiny()
        };
        let s = match open_with(t.bytes(), Limits::DEFAULT) {
            Ok(s) => s,
            Err(e) => panic!("the open failed: {e}"),
        };
        let a: Vec<(&str, u32, u32)> = s
            .associated()
            .iter()
            .map(|a| (a.name.as_str(), a.width, a.height))
            .collect();
        assert_eq!(a, [("label", 0, 0), ("macro", 24, 16)]);
        assert!(s.read_associated("label").is_err());
        assert!(block_on(s.read_associated_async("label")).is_err());
        assert_eq!(s.read_associated("macro").unwrap().width(), 24);
        assert_eq!(
            s.read(Region::level(0, 300, 150, 1, 1)).unwrap().as_bytes(),
            [0, 0, 0]
        );
    }
}

/// A damaged label or macro (bad base64, not a JPEG) is refused with its reason when it is
/// read.
#[test]
fn a_damaged_label_is_refused_with_its_reason() {
    let cases = [
        ("QQ==QUJD".to_string(), "iSyntax base64"),
        (enc(b"not a JPEG at all"), "JPEG: no SOI"),
        (enc(&[0xff, 0xd8]), "iSyntax: label is not a JPEG"),
    ];
    for (label, what) in cases {
        let t = Tiny {
            label: Some(label),
            ..tiny()
        };
        let s = match open_with(t.bytes(), Limits::DEFAULT) {
            Ok(s) => s,
            Err(e) => panic!("the open failed: {e}"),
        };
        let e = s.read_associated("label").expect_err("a damaged label");
        assert!(e.to_string().contains(what), "{e}");
    }
}

/// The error under any number of [`Error::Shared`].
fn unshared(e: &Error) -> &Error {
    match e {
        Error::Shared(inner) => unshared(inner),
        e => e,
    }
}

/// A label whose JPEG frame declares a width or height of 0 (a DNL height, or damaged) has no
/// size before its scan: it is listed with size 0 and each read fails with a JPEG decode error,
/// as recorded (not listed 24 x 0 and read as an empty image).
#[test]
fn a_label_frame_of_size_0_is_damaged() {
    let h = crate::codecs::jpeg_header(JPEG).unwrap().unwrap();
    for (w, hh) in [(24u16, 0u16), (0, 16), (0, 0)] {
        let mut jpeg = JPEG.to_vec();
        // SOF: marker, length (2), precision (1), height (2), width (2)
        jpeg[h.sof + 5..h.sof + 7].copy_from_slice(&hh.to_be_bytes());
        jpeg[h.sof + 7..h.sof + 9].copy_from_slice(&w.to_be_bytes());
        let bytes = Tiny {
            label: Some(enc(&jpeg)),
            ..tiny()
        }
        .bytes();
        let (gold, _dir) = golden("label-size-0", &bytes);
        let s = open(bytes);
        let listed: Vec<(&str, u32, u32)> = s
            .associated()
            .iter()
            .map(|a| (a.name.as_str(), a.width, a.height))
            .collect();
        assert_eq!(listed, [("label", 0, 0), ("macro", 24, 16)], "{w}x{hh}");
        let names: Vec<String> = s.associated().iter().map(|a| a.name.clone()).collect();
        assert_eq!(names, gold.associated_images());
        for _ in 0..2 {
            for e in [
                s.read_associated("label").map(drop).unwrap_err(),
                block_on(s.read_associated_async("label"))
                    .map(drop)
                    .unwrap_err(),
            ] {
                assert!(
                    matches!(
                        unshared(&e),
                        Error::Decode {
                            codec: CodecName::Jpeg,
                            ..
                        }
                    ),
                    "{w}x{hh}: {e:?}"
                );
                assert_eq!(e.kind(), ErrorKind::BadInput);
            }
        }
        // as recorded: the same kind of error, from the decoder
        let o = gold.read_associated_image("label").map(drop).unwrap_err();
        assert!(o.is("Decode/Jpeg"), "{w}x{hh}: {o:?}");
        assert_eq!(s.read_associated("macro").unwrap().width(), 24);
    }
}

/// A slide without its label or macro lists what it has, as recorded.
#[test]
fn associated_images_absent() {
    let t = Tiny {
        label: None,
        ..tiny()
    };
    let bytes = t.bytes();
    let (gold, _dir) = golden("no-label", &bytes);
    let s = open(bytes);
    let names: Vec<String> = s.associated().iter().map(|a| a.name.clone()).collect();
    assert_eq!(names, ["macro"]);
    assert_eq!(names, gold.associated_images());
    assert!(s.read_associated("label").is_err());
}

/// A blob that holds nothing in memory, as a store's: every read is a fetch.
pub(super) struct Fetched(pub(super) MemBlob);

impl Blob for Fetched {
    fn len(&self) -> u64 {
        self.0.len()
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        self.0.get(ranges, why)
    }
}

/// The label and macro are read after the open from the file itself: their fetches are not
/// charged to the open's request budget, however many times they are read. A budget too small
/// for the label's own read at open fails the open (it does not leave a broken label).
#[test]
fn associated_reads_are_not_open_requests() {
    let bytes = tiny().bytes();
    let open = |n| {
        let blob: Arc<dyn Blob> = Arc::new(Fetched(MemBlob::new(bytes.clone())));
        engine(Limits {
            open_requests: n,
            ..Limits::DEFAULT
        })
        .open(Location::Blob(blob))
        .ok()
    };
    // the smallest budget the open fits in
    let s = (1..=64)
        .find_map(open)
        .expect("the tiny file opens in 64 requests");
    for _ in 0..80 {
        assert_eq!(s.read_associated("label").unwrap().width(), 24);
        assert!(block_on(s.read_associated_async("macro")).is_ok());
    }
}

/// The label and the macro are decoded from the text the open kept from the header: reading
/// them asks the file for nothing (a store keeps no long metadata read).
#[test]
fn associated_reads_ask_the_file_for_nothing() {
    struct Counted(Fetched, std::sync::atomic::AtomicU64);
    impl Blob for Counted {
        fn len(&self) -> u64 {
            self.0.len()
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
            None
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            why: Access,
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.get(ranges, why)
        }
    }
    let blob = Arc::new(Counted(
        Fetched(MemBlob::new(tiny().bytes())),
        Default::default(),
    ));
    let s = engine(Limits::DEFAULT)
        .open(Location::Blob(blob.clone() as Arc<dyn Blob>))
        .unwrap();
    let gets = blob.1.load(std::sync::atomic::Ordering::Relaxed);
    for _ in 0..3 {
        assert_eq!(s.read_associated("label").unwrap().width(), 24);
        assert!(block_on(s.read_associated_async("macro")).is_ok());
    }
    assert_eq!(blob.1.load(std::sync::atomic::Ordering::Relaxed), gets);
}

/// A job that holds one slot of a decode pool until released: it says when it runs, then waits.
struct HoldsTheSlot {
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Synthesize for HoldsTheSlot {
    fn pieces(&self, rect: Px, out: &mut Vec<Px>) {
        out.push(rect);
    }

    fn key(&self, _: Px) -> crate::core::source::DerivedKey {
        crate::core::source::DerivedKey::Uncached
    }

    fn inputs(
        &self,
        _: Px,
        _: &crate::core::plan::Tables<'_>,
    ) -> std::result::Result<Vec<crate::core::source::Input>, crate::core::plan::PlanError> {
        Ok(Vec::new())
    }

    fn compose(
        &self,
        _: Px,
        _: &[Arc<crate::core::chunk::Chunk>],
        _: &crate::core::source::DecodeCx<'_>,
    ) -> Result<crate::core::chunk::Chunk> {
        let _ = self.started.send(());
        let _ = self.release.lock().unwrap().recv();
        Err(Error::Cancelled)
    }
}

/// An async associated read decodes on the engine's pool, not on the caller. With
/// the pool's one slot held by another job it waits for the slot, and ends once the slot is
/// free (decoded in `Mode::Caller`, it would end at once).
#[test]
fn an_async_associated_read_decodes_on_the_pool() {
    use std::{sync::mpsc, time::Duration};

    use crate::core::exec::DecodeJob;

    let engine = Engine::builder()
        .threads(1)
        .codecs(golden_codecs())
        .build()
        .unwrap();
    let slide = engine
        .open(Location::Blob(Arc::new(MemBlob::new(tiny().bytes()))))
        .unwrap();
    let (started, running) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let held = engine.core().pool().submit(DecodeJob::Compose {
        synth: Arc::new(HoldsTheSlot {
            started,
            release: std::sync::Mutex::new(released),
        }),
        piece: Px::new(0, 0, 1, 1),
        inputs: Vec::new(),
        limits: None,
    });
    running
        .recv_timeout(Duration::from_secs(10))
        .expect("the pool runs the job that holds its slot");
    let (tx, rx) = mpsc::channel();
    let s = slide.clone();
    std::thread::spawn(move || {
        let _ = tx.send(block_on(s.read_associated_async("macro")).map(|i| i.width()));
    });
    // correct code cannot end here: its decode waits for the slot
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "the associated image was decoded without the pool's slot"
    );
    release.send(()).unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the read ends once the slot is free")
            .unwrap(),
        24
    );
    assert!(block_on(held).is_err());
}

/// The async metadata calls of a local slide (its data regions, its ICC
/// profile, an associated image) run on the engine's local-I/O lane, off the caller's task, as
/// its reads do; those of a caller's blob stay on the caller's task.
#[test]
fn async_metadata_of_a_local_slide_leaves_the_callers_task() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::core::task::Spawn;

    /// Runs every future on a thread of its own, counting the futures of each lane.
    #[derive(Default)]
    struct Counting {
        plain: AtomicUsize,
        blocking: AtomicUsize,
    }
    impl Spawn for Counting {
        fn spawn(&self, fut: BoxFut<'static, ()>) {
            self.plain.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || block_on(fut));
        }
        fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
            self.blocking.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || block_on(fut));
        }
    }
    let counting = Arc::new(Counting::default());
    let engine = Engine::builder()
        .threads(2)
        .codecs(golden_codecs())
        .spawner(Arc::clone(&counting) as Arc<dyn Spawn>)
        .build()
        .unwrap();
    let counts = || {
        (
            counting.plain.load(Ordering::SeqCst),
            counting.blocking.load(Ordering::SeqCst),
        )
    };
    let (path, _dir) = scratch("lane", &tiny().bytes());
    let local = engine.open(&path).unwrap();
    let (plain, mut blocking) = counts();
    let regions = block_on(local.data_regions_async(0)).unwrap();
    assert_eq!(regions.len(), 1);
    assert!(counts().1 > blocking, "data regions on the caller's task");
    blocking = counts().1;
    assert_eq!(block_on(local.icc_profile_async()).unwrap(), None);
    assert!(
        counts().1 > blocking,
        "the ICC profile on the caller's task"
    );
    blocking = counts().1;
    let label = block_on(local.read_associated_async("label")).unwrap();
    assert_eq!((label.width(), label.height()), (24, 16));
    assert!(
        counts().1 > blocking,
        "an associated image on the caller's task"
    );
    assert_eq!(counts().0, plain, "a local slide's calls on the plain lane");
    // a caller's blob: its calls only await, on the caller's task
    let blob = engine
        .open(Location::Blob(Arc::new(MemBlob::new(tiny().bytes()))))
        .unwrap();
    let before = counts();
    assert_eq!(block_on(blob.data_regions_async(1)).unwrap().len(), 1);
    assert_eq!(block_on(blob.icc_profile_async()).unwrap(), None);
    assert!(block_on(blob.read_associated_async("macro")).is_ok());
    assert_eq!(
        counts(),
        before,
        "a caller's blob's calls left the caller's task"
    );
}

/// A blob whose bytes the test swaps after the open, as a file changed in place
/// (its version unchanged, as a local file whose times were set back).
struct Swapped(std::sync::Mutex<Bytes>);

impl Blob for Swapped {
    fn len(&self) -> u64 {
        self.0.lock().unwrap().len() as u64
    }

    fn version(&self) -> Option<Version> {
        Some(Version::Tag(Arc::from("one")))
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        let now = MemBlob::new(self.0.lock().unwrap().clone());
        Box::pin(async move { now.get(ranges, why).await })
    }
}

/// The label's text changed after the open (another JPEG of another size in the
/// same text, damaged base64, a JPEG cut short): reading it fails or gives the open's size,
/// never a buffer of another size, never a panic. The slide stays readable.
#[test]
fn a_label_changed_after_the_open() {
    let original = tiny().bytes();
    let text = enc(JPEG);
    let at = original
        .windows(text.len())
        .position(|w| w == text.as_bytes())
        .expect("the label's text is in the file");
    let sof = JPEG
        .windows(2)
        .position(|w| w == [0xff, 0xc0])
        .expect("a baseline JPEG");
    // the same JPEG declaring 32 rows (same length of text)
    let mut taller = JPEG.to_vec();
    taller[sof + 5..sof + 7].copy_from_slice(&32u16.to_be_bytes());
    // the same text with a pad character in the middle
    let mut padded = text.clone().into_bytes();
    padded[text.len() / 2] = b'=';
    // the JPEG's last half zeroed, same length
    let mut cut = JPEG.to_vec();
    let half = cut.len() / 2;
    cut[half..].fill(0);
    for (what, new) in [
        ("taller", enc(&taller).into_bytes()),
        ("padded", padded),
        ("cut", enc(&cut).into_bytes()),
    ] {
        assert_eq!(new.len(), text.len(), "{what}");
        let blob = Arc::new(Swapped(std::sync::Mutex::new(Bytes::from(
            original.clone(),
        ))));
        let s = engine(Limits::DEFAULT)
            .open(Location::Blob(blob.clone() as Arc<dyn Blob>))
            .unwrap();
        let mut changed = original.clone();
        changed[at..at + text.len()].copy_from_slice(&new);
        *blob.0.lock().unwrap() = Bytes::from(changed);
        match s.read_associated("label") {
            Ok(img) => {
                assert_eq!((img.width(), img.height()), (24, 16), "{what}");
                assert_eq!(img.as_bytes().len(), 24 * 16 * 3, "{what}");
            }
            Err(e) => eprintln!("{what}: {e}"),
        }
        assert!(s.read(Region::level(0, 0, 0, 4, 4)).is_ok(), "{what}");
    }
}

/// A label whose JPEG declares 65000 x 65000 pixels is listed with that size
/// and refused when read (no allocation of its size), as a hostile file.
#[test]
fn a_huge_label_is_refused_when_read() {
    let mut jpeg = JPEG.to_vec();
    let sof = jpeg.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    jpeg[sof + 5..sof + 7].copy_from_slice(&65000u16.to_be_bytes());
    jpeg[sof + 7..sof + 9].copy_from_slice(&65000u16.to_be_bytes());
    let t = Tiny {
        label: Some(enc(&jpeg)),
        ..tiny()
    };
    let s = open_with(t.bytes(), Limits::DEFAULT).unwrap();
    let e = s.read_associated("label").unwrap_err();
    eprintln!("huge label: {e}");
    assert!(block_on(s.read_associated_async("label")).is_err());
    assert_eq!(s.read_associated("macro").unwrap().width(), 24);
}

/// The real slides of the test data (`isyntax/v1.isyntax`, `isyntax/v2.i2syntax`): levels, mpp,
/// properties, the associated images (size and pixels), the data regions of every level and a read
/// at the middle of the first four levels, as recorded; opened a second time by the same engine,
/// the same slide and the same pixels.
#[rstest::rstest]
#[case::v1("isyntax/v1.isyntax", &[(158726, 91142), (79361, 45569), (39678, 22782)], (0.25, 0.25))]
#[case::v2("isyntax/v2.i2syntax", &[(171998, 71111), (85997, 35554), (42996, 17775)], (0.248192, 0.248192))]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn real_slides_match_the_golden_answers(
    #[case] rel: &str,
    #[case] levels: &[(u64, u64)],
    #[case] mpp: (f64, f64),
) {
    let path = lamelle_testkit::slides::slide(rel);
    let gold = golden!("isyntax", &path).unwrap();
    let engine = engine(Limits::DEFAULT);
    let opened = engine.open(path.as_path()).unwrap();
    let dims = |s: &Slide| -> Vec<(u64, u64, f64, u32, u32)> {
        s.levels()
            .iter()
            .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
            .collect()
    };
    let gold_dims: Vec<_> = gold
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height))
        .collect();
    assert_eq!(dims(&opened), gold_dims);
    let firsts: Vec<_> = dims(&opened).iter().map(|l| (l.0, l.1)).collect();
    assert_eq!(&firsts[..levels.len()], levels);
    let m = opened.info().mpp.expect("mpp");
    assert!(
        (m.0 - mpp.0).abs() < 1e-9 && (m.1 - mpp.1).abs() < 1e-9,
        "{m:?}"
    );
    assert_eq!(gold.mpp(), Some(m));
    assert_eq!(opened.properties(), gold.properties());
    let names: Vec<String> = opened.associated().iter().map(|a| a.name.clone()).collect();
    assert_eq!(names, gold.associated_images());
    for a in opened.associated() {
        let o = gold.read_associated_image(&a.name).unwrap();
        assert_eq!((a.width, a.height), (o.width, o.height), "{}", a.name);
        let n = opened.read_associated(&a.name).unwrap();
        assert_eq!(n.as_bytes(), o.data.as_slice(), "{}", a.name);
    }
    for level in 0..opened.levels().len() {
        let o: Vec<(i64, i64, u64, u64)> = gold
            .data_regions(level)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        let n: Vec<(i64, i64, u64, u64)> = opened
            .data_regions(level)
            .unwrap()
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        assert_eq!(n, o, "{rel} level {level}");
    }
    let reads = |s: &Slide| -> Vec<Vec<u8>> {
        s.levels()
            .iter()
            .take(4)
            .enumerate()
            .map(|(i, l)| {
                let r = Region::level(i, l.width as i64 / 2, l.height as i64 / 2, 300, 200);
                s.read(r).unwrap().into_bytes().to_vec()
            })
            .collect()
    };
    let got = reads(&opened);
    for (i, px) in got.iter().enumerate() {
        let l = opened.levels()[i];
        let o = gold
            .read_region(i, l.width as i64 / 2, l.height as i64 / 2, 300, 200)
            .unwrap();
        assert!(*px == o.data, "{rel} level {i}");
    }
    // opened again: the same slide, the same pixels
    let again = engine.open(path.as_path()).unwrap();
    assert_eq!(dims(&again), dims(&opened));
    assert_eq!(again.properties(), opened.properties());
    assert_eq!(again.associated(), opened.associated());
    assert_eq!(reads(&again), got);
}

/// The iSyntax fuzz seed: the tiny slide of these tests.
#[cfg(feature = "fuzzing")]
#[test]
#[ignore = "writes the fuzz seeds: LAMELLE_FUZZ_SEEDS=<dir>"]
fn write_fuzz_seed() {
    crate::fuzzing::write_fuzz_seed("isyntax", "tiny.isyntax", &tiny().bytes());
}
