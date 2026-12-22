//! The Aperio driver: its missing tiles, and the Aperio cases of the TIFF vendors on files
//! written byte by byte.

use std::{collections::HashSet, sync::Arc};

use lamelle_testkit::tiff::{Ent, LONG, Val, W, bytes_of, px, with, write};
use rstest::rstest;

use super::reader::{AperioIndex, Chain, Rebuild, carries_nothing, cover, mark_coarser};
use crate::{
    ByteSize,
    api::{Engine, Slide},
    core::{
        chunk::{Chunk, SlideId},
        geom::{Grid, Rect},
        io::{Blob, MemBlob},
        limits::Limits,
        plan::{MetaCache, Tables},
        source::{BlobId, ChunkIndex, Container, Input, Layout, Synthesize, Vendor},
        task::block_on,
    },
    formats::tiff::{TiffImage, testutil},
};

/// Two Aperio levels: 2560 x 256 in 10 x 1 tiles of 256, and 640 x 64 (downsample 4) in 3 x 1
/// tiles; tile `empty0` of level 0 and `empty1` of level 1 stored with no bytes.
fn levels(
    empty0: Option<usize>,
    empty1: Option<usize>,
) -> (Arc<MemBlob>, Arc<Chain>, Vec<TiffImage>) {
    let counts = |n: usize, empty: Option<usize>| {
        (0..n)
            .map(|i| if Some(i) == empty { 0 } else { 1 })
            .collect()
    };
    let (blob, tiff) = testutil::open(
        &[
            testutil::tiled_rgb(2560, 256, 256, 256, counts(10, empty0)),
            testutil::tiled_rgb(640, 64, 256, 256, counts(3, empty1)),
        ],
        &[0; 16],
    );
    let imgs: Vec<TiffImage> = (0..2)
        .map(|i| block_on(TiffImage::new(&tiff, &blob, i)).unwrap())
        .collect();
    (
        Arc::new(blob),
        Arc::new(Chain::new(BlobId(0), imgs.clone())),
        imgs,
    )
}

/// What `level`'s Aperio index says of every tile: stored or not.
fn stored(blob: &Arc<MemBlob>, chain: &Arc<Chain>, imgs: &[TiffImage], level: u16) -> Vec<bool> {
    let img = &imgs[usize::from(level)];
    let Layout::Grid { index, grid } = img.level(BlobId(0), 0, level, 1.0).layout else {
        panic!("a grid");
    };
    let index = AperioIndex::new(index, Arc::clone(chain), level);
    let blobs: Vec<Arc<dyn Blob>> = vec![Arc::clone(blob) as Arc<dyn Blob>];
    let cache = MetaCache::new(1 << 20);
    let limits = Limits::default();
    let t = Tables::new(&blobs, &cache, SlideId(1), &limits);
    let chunks: Vec<u64> = (0..grid.chunks().unwrap()).collect();
    let mut out = Vec::new();
    index.locate_many(&chunks, &t, &mut out).ok().unwrap();
    out.iter().map(Option::is_some).collect()
}

fn missing(v: &[bool]) -> HashSet<usize> {
    v.iter()
        .enumerate()
        .filter(|(_, s)| !**s)
        .map(|(i, _)| i)
        .collect()
}

/// A missing level-0 tile marks the level-1 tile covering the same pixels (level-0 pixel x
/// / 4): tile 9 (2304..2560) is in level-1 tile 2 (576..640), tile 3 (768..1024) in tile 0
/// (192..256).
#[rstest]
#[case::first(0, vec![0])]
#[case::fourth(3, vec![0])]
#[case::fifth(4, vec![1])]
#[case::ninth(8, vec![2])]
#[case::last(9, vec![2])]
fn missing_tiles_follow_the_pixels(#[case] empty0: usize, #[case] want: Vec<usize>) {
    let (blob, chain, imgs) = levels(Some(empty0), None);
    assert_eq!(
        missing(&stored(&blob, &chain, &imgs, 0)),
        HashSet::from([empty0])
    );
    // mapped by pixels: 10 tiles over 3 do not divide evenly
    assert_eq!(
        missing(&stored(&blob, &chain, &imgs, 1)),
        want.into_iter().collect()
    );
}

#[test]
fn missing_tiles_of_both_levels() {
    let (blob, chain, imgs) = levels(Some(0), Some(2));
    assert_eq!(
        missing(&stored(&blob, &chain, &imgs, 1)),
        HashSet::from([0, 2])
    );
    let (blob, chain, imgs) = levels(None, None);
    assert!(missing(&stored(&blob, &chain, &imgs, 1)).is_empty());
    assert!(missing(&stored(&blob, &chain, &imgs, 0)).is_empty());
}

/// Level 0 has nothing to rebuild from (its missing tiles are background: the driver gives it
/// no `Missing::Derive`); levels far smaller than the one before are not rebuilt either. A
/// rebuilt tile reads its window of the finer level with alpha; a piece that is not a whole
/// tile is refused (a reduced read never asks for one: the executor refuses it or draws the
/// whole tile, `reduced_read_of_a_rebuilt_chunk_is_refused`).
#[test]
fn missing_tiles_not_rebuilt() {
    let (_, _, imgs) = levels(None, None);
    let (finer, grid) = (imgs[0].grid(), imgs[1].grid());
    let r = Rebuild::new(finer, grid, 0, Limits::default().decode_pixels);
    let blobs: Vec<Arc<dyn Blob>> = Vec::new();
    let cache = MetaCache::new(1 << 20);
    let limits = Limits::default();
    let t = Tables::new(&blobs, &cache, SlideId(1), &limits);
    let tile = Rect::new(256, 0, 256, 256);
    let Ok(inputs) = r.inputs(tile, &t) else {
        panic!("inputs");
    };
    let [
        Input::Read {
            level, rect, alpha, ..
        },
    ] = inputs.as_slice()
    else {
        panic!("one nested read");
    };
    assert_eq!((*level, *alpha), (0, true));
    // ratio 4: 4 x 256 + 2 a side, from pixel 4 x 256
    assert_eq!(*rect, Rect::new(1024, 0, 1026, 1026));
    assert!(
        r.inputs(Rect::new(128, 0, 128, 128), &t).is_err(),
        "not a whole tile"
    );
    let mut small = grid;
    small.extent.w = 2560 / 65;
    let r = Rebuild::new(finer, small, 0, Limits::default().decode_pixels);
    assert!(matches!(r.inputs(tile, &t).as_deref(), Ok([])));
    let cx = crate::core::source::DecodeCx {
        bufs: &crate::core::buf::BufPool::new(16),
        limits: &limits,
    };
    assert!(matches!(r.compose(tile, &[], &cx), Ok(Chunk::Absent)));
}

/// A JPEG tile whose first bytes are `11` or `ff 11` (its marker overwritten) decodes as absent
/// when its codec says so (Aperio levels): the executor then draws it from the finer level.
/// Other first bytes, and the same bytes under a codec that does not say so, are decoded.
#[rstest]
#[case::marker_gone(&[0x11, 0x22], true)]
#[case::marker_overwritten(&[0xff, 0x11], true)]
#[case::jpeg(&[0xff, 0xd8], false)]
#[case::other(&[0x00, 0x11], false)]
#[case::one_byte(&[0x11], false)]
fn overwritten_jpeg_tiles_decode_as_absent(#[case] head: &[u8], #[case] absent: bool) {
    use crate::{
        codecs::CodecSet,
        core::{
            buf::BufPool,
            error::ChunkAt,
            geom::Size,
            source::{Codec, DecodeCx, DecodeReq, Decoders, FrameRule, JpegColor},
        },
    };
    let set = CodecSet::new();
    let (bufs, limits) = (BufPool::new(0), Limits::DEFAULT);
    let cx = DecodeCx {
        bufs: &bufs,
        limits: &limits,
    };
    let req = DecodeReq {
        region: None,
        reduce: 0,
        expect: Size { w: 16, h: 16 },
        at: ChunkAt {
            image: 0,
            level: 1,
            index: 0,
        },
    };
    let mut stream = head.to_vec();
    if stream.len() > 1 {
        stream.resize(64, 0);
    }
    let parts = [bytes::Bytes::from(stream)];
    for flag in [true, false] {
        let codec = Codec::Jpeg {
            tables: None,
            color: JpegColor::Rgb,
            invert: false,
            frame: FrameRule::Within(Size { w: 16, h: 16 }),
            overwritten_absent: flag,
        };
        let got = set.decode(&codec, &parts, &req, &cx);
        // not a JPEG stream: decoded, it fails
        assert_eq!(
            matches!(got, Ok(Chunk::Absent)),
            flag && absent,
            "flag {flag}: {:?}",
            got.as_ref().err()
        );
        assert_eq!(got.is_err(), !(flag && absent), "flag {flag}");
    }
}

// --- the Aperio cases of the TIFF vendors ---

const APERIO: &str =
    "Aperio Image Library v12.0.15\r\n64x48 [0,0 64x48] (16x16) RAW|AppMag = 20|MPP = 0.5";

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

/// One uncompressed RGB strip of `w`x`h` pixels of the pattern, appended; its entries.
fn stripped(w: &mut W, width: u32, height: u32) -> Vec<Ent> {
    let mut d = Vec::new();
    for y in 0..height {
        for x in 0..width {
            d.extend_from_slice(&px(x, y));
        }
    }
    let at = w.blob(&d);
    let mut e = w.rgb_tags(width, height);
    e.extend([w.long(273, at as u32), w.long(279, d.len() as u32)]);
    e
}

/// A 64 x 48 level of 16-pixel tiles with `tags`, its 32 x 24 half, then the directories
/// `extra` writes.
fn two_levels(tags: Vec<Ent>, extra: impl FnOnce(&mut W) -> Vec<Vec<Ent>>) -> Vec<u8> {
    let mut w = W::classic();
    let mut e0 = w.rgb_tiled(64, 48, 16, px);
    for t in tags {
        e0 = with(e0, t);
    }
    let e1 = w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y));
    let more = extra(&mut w);
    let mut dirs = vec![w.ifd(&e0), w.ifd(&e1)];
    for e in more {
        dirs.push(w.ifd(&e));
    }
    w.chain(&dirs);
    w.finish()
}

fn ascii(tag: u16, s: &str) -> Ent {
    W::classic().ascii(tag, s)
}

/// An Aperio file is read by the Aperio driver; the description is case sensitive.
#[rstest]
#[case::aperio(APERIO, "aperio")]
#[case::case_sensitive("aperio Image Library|MPP = 1", "generic-tiff")]
fn aperio_is_detected_by_its_description(#[case] desc: &str, #[case] flavor: &str) {
    let (p, _dir) = write(
        "detect.tif",
        &two_levels(vec![ascii(270, desc)], |_| vec![]),
    );
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().flavor, flavor);
    assert_eq!(s.info().container, Container::Tiff);
    check_window(&s, 0, (0, 0, 64, 48), pattern(64, 48, 1));
}

/// Aperio level 1 tiles stored with zero bytes are drawn from level 0, 2 x 2 pixels averaged.
#[test]
fn aperio_missing_tiles_are_drawn_from_the_finer_level() {
    let mut w = W::classic();
    let e0 = with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, APERIO));
    let mut e1 = w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y));
    // tile (0, 0) of level 1: zero bytes
    let mut counts = bytes_of(&e1, 325);
    counts[..4].copy_from_slice(&0u32.to_le_bytes());
    e1 = with(
        e1,
        Ent {
            tag: 325,
            typ: LONG,
            count: 4,
            val: Val::Bytes(counts),
        },
    );
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    let (p, _dir) = write("aperio.svs", &w.finish());
    let s = engine().open(&p).unwrap();
    assert_eq!(s.info().vendor, Some(Vendor::Aperio));
    for _ in 0..2 {
        check_window(&s, 1, (0, 0, 32, 24), |x, y| {
            let (x, y) = (x as u32, y as u32);
            Some(if x < 16 && y < 16 {
                [
                    2 * x as u8 + 1,
                    2 * y as u8 + 1,
                    ((2 * x) ^ (2 * y)) as u8 + 1,
                ]
            } else {
                px(2 * x, 2 * y)
            })
        });
    }
    check_window(&s, 0, (0, 0, 64, 48), pattern(64, 48, 1));
}

/// Aperio level 0 tiles stored empty read as background: nothing finer to draw them from.
#[test]
fn aperio_missing_level_0_tiles_are_background() {
    let mut w = W::classic();
    let mut e0 = with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, APERIO));
    let mut counts = bytes_of(&e0, 325);
    counts[4 * 5..4 * 6].copy_from_slice(&0u32.to_le_bytes());
    e0 = with(
        e0,
        Ent {
            tag: 325,
            typ: LONG,
            count: 12,
            val: Val::Bytes(counts),
        },
    );
    let d = w.ifd(&e0);
    w.set_first(d);
    let (p, _dir) = write("aperio0.svs", &w.finish());
    let s = engine().open(&p).unwrap();
    check_window(&s, 0, (0, 0, 64, 48), |x, y| {
        let hole = (16..32).contains(&x) && (16..32).contains(&y);
        (!hole).then(|| px(x as u32, y as u32))
    });
}

/// An Aperio level 0 whose tile table is broken: the coarser level still reads.
#[test]
fn aperio_broken_level_0_table_leaves_level_1_readable() {
    let mut w = W::classic();
    let e0 = with(
        with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, APERIO)),
        W::raw(325, LONG, 12, 1 << 30),
    );
    let e1 = w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y));
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    let (p, _dir) = write("aperio-bad0.svs", &w.finish());
    let s = engine().open(&p).unwrap();
    let e = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 16, 16))
        .unwrap_err();
    assert!(e.to_string().contains("outside"), "{e}");
    check_window(&s, 1, (0, 0, 32, 24), pattern(32, 24, 2));
}

/// The MPP of the description gives `openslide.mpp-*` as written; the typed mpp only when it
/// is a positive finite number, its decimal separator a point or a comma.
#[rstest]
#[case::plain("0.2525", Some(0.2525))]
#[case::decimal_comma("0,4990", Some(0.499))]
#[case::two_commas("0,4,9", None)]
#[case::nan("NaN", None)]
#[case::inf("inf", None)]
#[case::negative("-0.5", None)]
#[case::zero("0", None)]
#[case::overflow("1e400", None)]
#[case::text("about 0.25", None)]
fn aperio_mpp(#[case] mpp: &str, #[case] want: Option<f64>) {
    let desc = format!("Aperio Image Library v1|AppMag = 40|MPP = {mpp}|=empty key|no pair");
    let (p, _dir) = write("mpp.svs", &two_levels(vec![ascii(270, &desc)], |_| vec![]));
    let s = engine().open(&p).unwrap();
    assert_eq!(s.properties()["aperio.MPP"], mpp);
    assert_eq!(s.properties()["openslide.mpp-x"], mpp);
    assert_eq!(s.properties()["openslide.objective-power"], "40");
    assert_eq!(s.info().mpp, want.map(|v| (v, v)));
    assert_eq!(s.info().objective_power, Some(40.0));
    assert!(!s.properties().contains_key("aperio.no pair"));
}

/// Aperio associated images: the second directory is the thumbnail, then NewSubfileType 1 the
/// label and 9 the macro. One whose strip is out of the file is listed and fails alone; one
/// declaring 2^30 pixels is refused before anything is allocated.
#[test]
fn aperio_associated_images_fail_alone() {
    let mut w = W::classic();
    let e0 = with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, APERIO));
    let thumb = stripped(&mut w, 16, 12);
    let label = with(stripped(&mut w, 20, 10), w.long(254, 1));
    let label = with(label, w.long(273, 1 << 30));
    let mac = with(stripped(&mut w, 8, 8), w.long(254, 9));
    let mac = with(with(mac, w.long(256, 1 << 15)), w.long(257, 1 << 15));
    let d = [w.ifd(&e0), w.ifd(&thumb), w.ifd(&label), w.ifd(&mac)];
    w.chain(&d);
    let (p, _dir) = write("assoc.svs", &w.finish());
    let s = engine().open(&p).unwrap();
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["thumbnail", "label", "macro"]);
    let t = s.read_associated("thumbnail").unwrap();
    assert_eq!((t.width(), t.height()), (16, 12));
    assert_eq!(&t.as_bytes()[(5 * 16 + 7) * 3..][..3], &px(7, 5));
    for _ in 0..2 {
        let e = s.read_associated("label").unwrap_err();
        assert!(e.to_string().contains("outside"), "{e}");
        let e = s.read_associated("macro").unwrap_err();
        assert!(
            e.to_string().contains("associated image of 32768x32768"),
            "{e}"
        );
        check_window(&s, 0, (0, 0, 64, 48), pattern(64, 48, 1));
    }
    assert!(matches!(
        s.read_associated("Label"),
        Err(crate::core::error::Error::NoAssociatedImage(n)) if n == "Label"
    ));
}

/// An associated image in several strips (its rows per strip below its height) reads whole.
#[test]
fn aperio_associated_image_in_strips() {
    let mut w = W::classic();
    let e0 = with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, APERIO));
    let mut d = Vec::new();
    for y in 0..12u32 {
        for x in 0..16u32 {
            d.extend_from_slice(&px(x, y));
        }
    }
    let at = w.blob(&d) as u32;
    let strip = 16 * 5 * 3;
    let mut thumb = w.rgb_tags(16, 12);
    thumb.extend([
        w.long(278, 5),
        w.longs(273, &[at, at + strip, at + 2 * strip]),
        w.longs(279, &[strip, strip, 16 * 2 * 3]),
    ]);
    let dirs = [w.ifd(&e0), w.ifd(&thumb)];
    w.chain(&dirs);
    let (p, _dir) = write("strips.svs", &w.finish());
    let s = engine().open(&p).unwrap();
    let t = s.read_associated("thumbnail").unwrap();
    assert_eq!((t.width(), t.height()), (16, 12));
    for y in 0..12u32 {
        for x in 0..16u32 {
            let at = ((y * 16 + x) * 3) as usize;
            assert_eq!(&t.as_bytes()[at..at + 3], &px(x, y), "{x},{y}");
        }
    }
}

/// An Aperio associated image whose directory cannot be read at all is left out; the slide
/// opens.
#[test]
fn aperio_unreadable_associated_directory_is_left_out() {
    let bytes = two_levels(vec![ascii(270, APERIO)], |w| {
        vec![with(stripped(w, 16, 12), w.short(259, 99))]
    });
    let (p, _dir) = write("assoc2.svs", &bytes);
    let s = engine().open(&p).unwrap();
    // the second directory is the 32 x 24 level: tiled, so the third would be a label only
    // with NewSubfileType 1
    assert!(s.associated().is_empty());
    assert_eq!(s.levels().len(), 2);
}

/// An Aperio of one tiled level, a thumbnail (the second directory), and a label in three
/// strips (NewSubfileType 1; its directory's arrays out of line, read when the label is opened)
/// stored with compression `label_compression`.
fn with_thumbnail_and_label(label_compression: u16) -> Vec<u8> {
    let mut w = W::classic();
    let e0 = with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, APERIO));
    let thumb = stripped(&mut w, 16, 12);
    let mut d = Vec::new();
    for y in 0..12u32 {
        for x in 0..16u32 {
            d.extend_from_slice(&px(x, y));
        }
    }
    let at = w.blob(&d) as u32;
    let strip = 16 * 5 * 3;
    let mut label = w.rgb_tags(16, 12);
    label.extend([
        w.long(254, 1),
        w.long(278, 5),
        w.longs(273, &[at, at + strip, at + 2 * strip]),
        w.longs(279, &[strip, strip, 16 * 2 * 3]),
    ]);
    let label = with(label, w.short(259, label_compression));
    let dirs = [w.ifd(&e0), w.ifd(&thumb), w.ifd(&label)];
    w.chain(&dirs);
    w.finish()
}

/// A damaged Aperio associated image (a compression no reader knows) is left out, as
/// recorded; the others and the levels stay.
#[test]
fn aperio_damaged_label_is_left_out() {
    let bytes = with_thumbnail_and_label(99);
    let (p, _dir) = write("damaged-label.svs", &bytes);
    let s = engine().open(&p).unwrap();
    golden_summary!("aperio", &p);
    let gold = golden!("aperio", &p).unwrap();
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        (s.info().flavor, names, gold.associated_images()),
        ("aperio", vec!["thumbnail"], &["thumbnail".to_string()][..])
    );
    check_window(&s, 0, (0, 0, 64, 48), pattern(64, 48, 1));
}

/// A read of an associated image's directory failing (the storage: it may read next time) fails
/// the open; it is not taken for a damaged image, left out.
/// Each awaited step of the open fails in turn: every open either fails or has both images.
#[test]
fn a_storage_fault_on_an_aperio_associated_image_fails_the_open() {
    use crate::{
        core::error::ErrorKind,
        formats::restart_damage::{faults_leave_nothing_out, open_each_step_failing},
    };
    let bytes = with_thumbnail_and_label(1);
    let (p, _dir) = write("assoc-clean.svs", &bytes);
    let clean = engine().open(&p).unwrap();
    let names: Vec<&str> = clean.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["thumbnail", "label"]);
    faults_leave_nothing_out("assoc.svs", bytes.clone());
    let opens = open_each_step_failing(&[("assoc.svs", bytes)], "assoc.svs");
    assert!(opens.iter().any(Result::is_err));
    assert!(opens.len() > 3, "{} steps", opens.len());
    for (k, r) in opens.iter().enumerate() {
        match r {
            Ok(s) => {
                assert_eq!(s.info().flavor, "aperio", "step {k}");
                let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
                assert_eq!(names, ["thumbnail", "label"], "step {k}");
            }
            Err(e) => assert_eq!(e.kind(), ErrorKind::Retryable, "step {k}: {e}"),
        }
    }
}

/// The file of `aperio_missing_tiles_are_drawn_from_the_finer_level`: level 1 tile 0 stored
/// with zero bytes, drawn from level 0.
fn rebuilt_file(name: &str) -> (std::path::PathBuf, lamelle_testkit::slides::TempDir) {
    let mut w = W::classic();
    let e0 = with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, APERIO));
    let mut e1 = w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y));
    let mut counts = bytes_of(&e1, 325);
    counts[..4].copy_from_slice(&0u32.to_le_bytes());
    e1 = with(
        e1,
        Ent {
            tag: 325,
            typ: LONG,
            count: 4,
            val: Val::Bytes(counts),
        },
    );
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    write(name, &w.finish())
}

/// Level 1 of [`rebuilt_file`]: tile 0 the mean of the 2 x 2 level-0 pixels it covers.
fn rebuilt(x: i64, y: i64) -> Option<[u8; 3]> {
    let (x, y) = (x as u32, y as u32);
    Some(if x < 16 && y < 16 {
        [
            2 * x as u8 + 1,
            2 * y as u8 + 1,
            ((2 * x) ^ (2 * y)) as u8 + 1,
        ]
    } else {
        px(2 * x, 2 * y)
    })
}

/// Level 1 of [`rebuilt_file`] when its tile 0 is not rebuilt: white there.
fn not_rebuilt(x: i64, y: i64) -> Option<[u8; 3]> {
    let (x, y) = (x as u32, y as u32);
    Some(if x < 16 && y < 16 {
        [255; 3]
    } else {
        px(2 * x, 2 * y)
    })
}

/// A lower `decode_pixels`, under which the rebuilt tile's window (34 x 34) is not drawn.
fn tight() -> crate::OpenOptions {
    crate::OpenOptions::default().with_limits(Limits {
        decode_pixels: 1000,
        ..Limits::default()
    })
}

/// One file opened twice on one engine, once with a lower `decode_pixels`.
/// The tight slide's rebuilt tile is not drawn (white under that limit); the
/// plain slide must still read the rebuilt pixels, whichever reads first.
#[rstest]
#[case::tight_first(true)]
#[case::plain_first(false)]
fn limits_of_one_open_do_not_change_another_opens_pixels(#[case] tight_first: bool) {
    let (p, _dir) = rebuilt_file("limits.svs");
    let engine = engine();
    let tight = engine.open_with(&p, tight()).unwrap();
    let plain = engine.open(&p).unwrap();
    assert_ne!(tight.state().id, plain.state().id, "two limits, two ids");
    if tight_first {
        check_window(&tight, 1, (0, 0, 32, 24), not_rebuilt);
        check_window(&plain, 1, (0, 0, 32, 24), rebuilt);
    } else {
        check_window(&plain, 1, (0, 0, 32, 24), rebuilt);
        check_window(&tight, 1, (0, 0, 32, 24), not_rebuilt);
    }
}

/// Control for R-1: the plain slide alone reads the rebuilt pixels, the tight one alone does
/// not, and an open whose limits equal the engine's shares the plain slide's id and cache.
#[test]
fn plain_and_tight_opens_alone() {
    let (p, _dir) = rebuilt_file("limits-alone.svs");
    let engine = engine();
    let plain = engine.open(&p).unwrap();
    check_window(&plain, 1, (0, 0, 32, 24), rebuilt);
    let same = engine
        .open_with(
            &p,
            crate::OpenOptions::default().with_limits(Limits::default()),
        )
        .unwrap();
    assert_eq!(
        same.state().id,
        plain.state().id,
        "the engine's limits: one id"
    );
    let (p2, _dir2) = rebuilt_file("limits-alone-tight.svs");
    check_window(
        &engine.open_with(&p2, tight()).unwrap(),
        1,
        (0, 0, 32, 24),
        not_rebuilt,
    );
}

/// An open whose own limits differ in any one limit
/// gets an id of its own. For each of the thirteen limits, two opens with that limit lowered to
/// two other values get two ids, neither the plain open's nor another limit's; an open under
/// the same own limits again shares its id.
#[test]
fn each_limit_of_an_open_is_in_its_identity() {
    let (p, _dir) = rebuilt_file("every-limit.svs");
    let engine = engine();
    let lower: [fn(&mut Limits, u64); 13] = [
        |l, by| l.read_bytes = ByteSize::bytes(l.read_bytes.as_bytes() / by),
        |l, by| l.tile_bytes = ByteSize::bytes(l.tile_bytes.as_bytes() / by),
        |l, by| l.image_bytes = ByteSize::bytes(l.image_bytes.as_bytes() / by),
        |l, by| l.decode_pixels /= by,
        |l, by| l.j2k_decoder_bytes = ByteSize::bytes(l.j2k_decoder_bytes.as_bytes() / by),
        |l, by| l.j2k_tiles /= by,
        |l, by| l.tag_bytes = ByteSize::bytes(l.tag_bytes.as_bytes() / by),
        |l, by| l.tiff_entries /= by,
        |l, by| l.tile_table_bytes = ByteSize::bytes(l.tile_table_bytes.as_bytes() / by),
        |l, by| l.planned_tiles /= by,
        |l, by| l.plan_rounds /= by,
        |l, by| l.derive_depth /= by,
        |l, by| l.open_requests /= by,
    ];
    let under = |f: fn(&mut Limits, u64), by: u64| {
        let mut l = Limits::default();
        f(&mut l, by);
        crate::OpenOptions::default().with_limits(l)
    };
    let plain = engine.open(&p).unwrap();
    let mut ids = vec![plain.state().id];
    let mut held = vec![plain];
    for (i, f) in lower.iter().enumerate() {
        for by in [2, 4] {
            let s = engine.open_with(&p, under(*f, by)).unwrap();
            assert!(
                !ids.contains(&s.state().id),
                "limit {i} / {by} shares an id"
            );
            ids.push(s.state().id);
            let again = engine.open_with(&p, under(*f, by)).unwrap();
            assert_eq!(
                again.state().id,
                s.state().id,
                "limit {i} / {by}: the same limits, one id"
            );
            held.extend([s, again]);
        }
    }
}

/// An associated image read on the pool
/// (`read_associated_async`) is decoded under the open's own limits, as on the caller's thread:
/// a 16 x 12 thumbnail past an open's `decode_pixels` of 100 fails both ways, and reads under
/// the engine's.
#[test]
fn an_associated_image_is_decoded_under_the_opens_limits() {
    let mut w = W::classic();
    let e0 = with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, APERIO));
    let thumb = stripped(&mut w, 16, 12);
    let d = [w.ifd(&e0), w.ifd(&thumb)];
    w.chain(&d);
    let (p, _dir) = write("assoc-limits.svs", &w.finish());
    let engine = engine();
    let small = engine
        .open_with(
            &p,
            crate::OpenOptions::default().with_limits(Limits {
                decode_pixels: 100,
                ..Limits::default()
            }),
        )
        .unwrap();
    for got in [
        small.read_associated("thumbnail"),
        block_on(small.read_associated_async("thumbnail")),
    ] {
        assert!(
            matches!(
                got,
                Err(crate::core::error::Error::LimitExceeded {
                    limit: crate::core::error::Limit::DecodePixels,
                    ..
                })
            ),
            "{:?}",
            got.err()
        );
    }
    let plain = engine.open(&p).unwrap();
    assert!(plain.read_associated("thumbnail").is_ok());
    assert!(block_on(plain.read_associated_async("thumbnail")).is_ok());
}

/// An Aperio file of `levels` levels, 2x smaller each, one row of 16-pixel RAW tiles.
fn deep(levels: u32) -> Vec<u8> {
    let mut w = W::classic();
    let mut dirs = Vec::new();
    for k in 0..levels {
        let width = 16u32 << (levels - 1 - k);
        let s = 1u32 << k;
        let mut e = w.rgb_tiled(width, 16, 16, move |x, y| px(x * s, y));
        if k == 0 {
            e = with(e, w.ascii(270, APERIO));
        }
        dirs.push(e);
    }
    let ifds: Vec<_> = dirs.iter().map(|e| w.ifd(e)).collect();
    w.chain(&ifds);
    w.finish()
}

/// `bytes` as `name` in a new store in memory on `engine`.
#[cfg(feature = "object-store")]
fn in_store(engine: &Engine, name: &str, bytes: &[u8]) -> crate::Location {
    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};
    let mem = Arc::new(InMemory::new());
    block_on(mem.put(&ObjPath::from(name), bytes.to_vec().into())).unwrap();
    let store: Arc<dyn ObjectStore> = mem;
    let key = format!("mem://{}", name.replace(['_', '.'], "-"));
    engine.remotes().with_client(&key, store).unwrap();
    crate::Location::Url(format!("{key}/{name}"))
}

/// An Aperio level finds its missing tiles through every finer level's
/// table. Read cold where the file is not mapped (pread, a store), the coarsest level of a deep
/// pyramid must load them within `plan_rounds` (8) on the first read, and read what was
/// recorded. Asked one level a round, ten levels took eleven rounds.
#[rstest]
#[case::nine(9)]
#[case::ten(10)]
#[case::twelve(12)]
fn a_cold_read_of_a_deep_aperio_level_fits_plan_rounds(#[case] levels: u32) {
    let bytes = deep(levels);
    let (p, _dir) = write(&format!("deep-{levels}.svs"), &bytes);
    let top = levels as usize - 1;
    golden_summary!("aperio", &p);
    let want = golden!("aperio", &p)
        .unwrap()
        .read_region(top, 0, 0, 16, 16)
        .unwrap()
        .data;
    let opened = vec![
        ("mapped", engine().open(&p).unwrap()),
        (
            "pread",
            engine()
                .open_with(&p, crate::OpenOptions::default().with_mmap(false))
                .unwrap(),
        ),
    ];
    #[cfg(feature = "object-store")]
    let opened = {
        let mut opened = opened;
        let e = engine();
        let loc = in_store(&e, &format!("deep-{levels}.svs"), &bytes);
        opened.push(("store", e.open(loc).unwrap()));
        opened
    };
    for (how, s) in opened {
        assert_eq!(s.levels().len(), levels as usize);
        let first = s.read(crate::ReadRequest::at_level(top, 0, 0, 16, 16));
        assert!(first.is_ok(), "{how}: cold read of level {top}: {first:?}");
        assert_eq!(first.unwrap().as_bytes(), want, "{how}");
    }
}

/// Twelve levels of one size whose tiles are all stored empty: each tile is drawn from the four
/// it meets of the level before, and without a cache each of those is made again for every tile
/// that needs it, 4^11 in all. The read ends at 512 times `decode_pixels`; a level near the
/// finest reads.
#[test]
fn chained_rebuilds_are_bounded() {
    let mut w = W::classic();
    let mut ifds = Vec::new();
    for k in 0..12 {
        let mut e = with_empty(
            w.rgb_tiled(64, 64, 16, px),
            16,
            &(0..16).collect::<Vec<_>>(),
        );
        if k == 0 {
            e = with(e, w.ascii(270, APERIO));
        }
        ifds.push(w.ifd(&e));
    }
    w.chain(&ifds);
    let (p, _dir) = write("chained.svs", &w.finish());
    let slide = Engine::builder()
        .threads(2)
        .tile_cache(0)
        .build()
        .unwrap()
        .open_with(&p, tight())
        .unwrap();
    assert_eq!(slide.levels().len(), 12);
    assert!(
        slide
            .read(crate::ReadRequest::at_level(2, 0, 0, 16, 16))
            .is_ok()
    );
    let e = slide
        .read(crate::ReadRequest::at_level(11, 0, 0, 16, 16))
        .unwrap_err();
    assert!(
        matches!(
            e.root(),
            crate::core::error::Error::LimitExceeded {
                limit: crate::core::error::Limit::DecodePixels,
                ..
            }
        ),
        "{e}"
    );
}

/// The tiles of level 1 are all stored empty, and level 0 is one deflate tile, decoded whole for
/// each of them when no cache holds it: 1024 times 2^18 pixels to paint 324 each. Those decoded
/// count too, over all the bands of the read.
#[test]
fn the_pixels_decoded_to_rebuild_tiles_are_bounded() {
    let mut w = W::classic();
    let tile = w.blob(&lamelle_testkit::damage::zlib_stored(&[7; 512 * 512 * 3]));
    let len = lamelle_testkit::damage::zlib_stored(&[7; 512 * 512 * 3]).len() as u64;
    let mut e0 = with(w.rgb_tags(512, 512), w.short(259, 8));
    e0.extend([
        w.long(322, 512),
        w.long(323, 512),
        w.offsets(324, &[tile]),
        w.offsets(325, &[len]),
    ]);
    let e0 = with(e0, w.ascii(270, APERIO));
    let e1 = with_empty(
        w.rgb_tiled(512, 512, 16, px),
        1024,
        &(0..1024).collect::<Vec<_>>(),
    );
    let ifds = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&ifds);
    let (p, _dir) = write("decoded.svs", &w.finish());
    let slide = Engine::builder()
        .threads(2)
        .tile_cache(0)
        .build()
        .unwrap()
        .open_with(
            &p,
            crate::OpenOptions::default().with_limits(Limits {
                decode_pixels: 512 * 512,
                ..Limits::default()
            }),
        )
        .unwrap();
    let few = slide
        .read(crate::ReadRequest::at_level(1, 0, 0, 64, 64))
        .unwrap();
    assert!(few.as_bytes().iter().all(|&v| v == 7));
    let e = slide
        .read(crate::ReadRequest::at_level(1, 0, 0, 512, 512))
        .unwrap_err();
    assert!(
        matches!(
            e.root(),
            crate::core::error::Error::LimitExceeded {
                limit: crate::core::error::Limit::DecodePixels,
                ..
            }
        ),
        "{e}"
    );
}

/// Two JPEG levels of the test kit's 64-pixel JPEG tiles (`data/codec/jpeg444.bin`): level 0 a
/// 128 x 128 image of four, level 1 a 64 x 64 image of the fifth; tile `overwrite` (level,
/// tile) starts with `head` instead of its JPEG marker.
/// Photometric of [`jpeg_levels`]: YCbCr, as the streams are coded.
const PHOTOMETRIC: u16 = 6;

fn jpeg_levels(overwrite: (usize, usize), head: [u8; 2]) -> Vec<u8> {
    let codec: &[u8] = include_bytes!("../../../../lamelle-testkit/data/codec/jpeg444.bin");
    let mut tiles = Vec::new();
    let mut rest = codec;
    while rest.len() > 4 {
        let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        tiles.push(rest[4..4 + len].to_vec());
        rest = &rest[4 + len..];
    }
    let mut w = W::classic();
    let level = |w: &mut W, side: u32, tiles: &[Vec<u8>], l: usize| {
        let mut offsets = Vec::new();
        let mut counts = Vec::new();
        for (i, t) in tiles.iter().enumerate() {
            let mut t = t.clone();
            if overwrite == (l, i) {
                t[..2].copy_from_slice(&head);
            }
            counts.push(t.len() as u32);
            offsets.push(w.blob(&t) as u32);
        }
        vec![
            w.long(256, side),
            w.long(257, side),
            w.shorts(258, &[8, 8, 8]),
            w.short(259, 7),
            w.short(262, PHOTOMETRIC),
            w.short(277, 3),
            w.short(284, 1),
            w.short(322, 64),
            w.short(323, 64),
            w.longs(324, &offsets),
            w.longs(325, &counts),
        ]
    };
    let e0 = with(level(&mut w, 128, &tiles[..4], 0), w.ascii(270, APERIO));
    let e1 = level(&mut w, 64, &tiles[4..5], 1);
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    w.finish()
}

/// An engine of two decode threads.
fn golden_engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// A JPEG tile whose marker the scanner overwrote is drawn from
/// the finer level, with the check in the decode (no read of the
/// tile's first bytes while planning). Cold and warm, mapped, read with pread and from a store:
/// every level as recorded. Level 1's tile is rebuilt from level 0; level 0's has
/// nothing finer and reads as background.
#[rstest]
#[case::level1_gone((1, 0), [0x11, 0x22])]
#[case::level1_overwritten((1, 0), [0xff, 0x11])]
#[case::level0_overwritten((0, 1), [0xff, 0x11])]
#[case::none((9, 9), [0xff, 0xd8])]
fn overwritten_jpeg_tiles_are_drawn_as_recorded(
    #[case] overwrite: (usize, usize),
    #[case] head: [u8; 2],
) {
    let bytes = jpeg_levels(overwrite, head);
    let name = format!("marker-{}-{}-{:02x}.svs", overwrite.0, overwrite.1, head[1]);
    let (p, _dir) = write(&name, &bytes);
    golden_summary!("aperio", &p);
    let gold = golden!("aperio", &p).unwrap();
    let want: Vec<Vec<u8>> = [(0usize, 128u32), (1, 64)]
        .iter()
        .map(|&(l, side)| gold.read_region(l, 0, 0, side, side).unwrap().data)
        .collect();
    if overwrite.0 == 1 {
        // rebuilt, not white and not the stored tile
        assert!(want[1].iter().any(|&v| v != 255));
    }
    let opened = vec![
        ("mapped", golden_engine().open(&p).unwrap()),
        (
            "pread",
            golden_engine()
                .open_with(&p, crate::OpenOptions::default().with_mmap(false))
                .unwrap(),
        ),
    ];
    #[cfg(feature = "object-store")]
    let opened = {
        let mut opened = opened;
        let e = golden_engine();
        let loc = in_store(&e, &name, &bytes);
        opened.push(("store", e.open(loc).unwrap()));
        opened
    };
    for (how, s) in opened {
        assert_eq!(s.info().flavor, "aperio");
        // level 1 first: its rebuild reads level 0 cold
        for pass in ["cold", "warm"] {
            for &(l, side) in &[(1usize, 64u32), (0, 128)] {
                let got = s
                    .read(crate::ReadRequest::at_level(l, 0, 0, side, side))
                    .unwrap();
                assert_eq!(got.as_bytes(), want[l], "{how} {pass} level {l}");
            }
        }
    }
}

/// A file with nothing at hand, as on a store, that records the ranges of every `get` asked
/// with [`Access::Metadata`](crate::core::io::Access::Metadata), one entry a call.
#[cfg(feature = "object-store")]
struct Recorded {
    bytes: MemBlob,
    metadata: std::sync::Mutex<Vec<Vec<std::ops::Range<u64>>>>,
}

#[cfg(feature = "object-store")]
impl Blob for Recorded {
    fn len(&self) -> u64 {
        self.bytes.len()
    }

    fn version(&self) -> Option<crate::Version> {
        Some(crate::Version::Tag("v1".into()))
    }

    fn try_get(&self, _: std::ops::Range<u64>) -> Option<bytes::Bytes> {
        None
    }

    fn get<'a>(
        &'a self,
        ranges: &'a [std::ops::Range<u64>],
        why: crate::core::io::Access,
    ) -> crate::core::io::BoxFut<'a, crate::Result<Vec<bytes::Bytes>>> {
        if why == crate::core::io::Access::Metadata {
            self.metadata.lock().unwrap().push(ranges.to_vec());
        }
        self.bytes.get(ranges, why)
    }
}

/// A directory of one [`Recorded`] file, `slide.svs`.
#[cfg(feature = "object-store")]
struct RecordedDir(Arc<Recorded>);

#[cfg(feature = "object-store")]
impl crate::core::io::Dir for RecordedDir {
    fn open<'a>(
        &'a self,
        path: &'a str,
    ) -> crate::core::io::BoxFut<'a, crate::Result<Arc<dyn Blob>>> {
        let got: crate::Result<Arc<dyn Blob>> = if path == "slide.svs" {
            Ok(Arc::clone(&self.0) as Arc<dyn Blob>)
        } else {
            Err(crate::Error::not_found(path))
        };
        Box::pin(std::future::ready(got))
    }

    fn list<'a>(
        &'a self,
        _: &'a str,
        _: usize,
    ) -> crate::core::io::BoxFut<'a, crate::Result<Vec<crate::Entry>>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    fn is_dir<'a>(&'a self, _: &'a str) -> crate::core::io::BoxFut<'a, crate::Result<bool>> {
        Box::pin(std::future::ready(Ok(false)))
    }
}

/// A cold read of an Aperio JPEG level reads its tables and no tile byte
/// while planning. The tables of both levels come in one metadata round; a peek at each
/// tile's first two bytes would be one more.
#[cfg(feature = "object-store")]
#[test]
fn a_cold_read_of_an_aperio_jpeg_level_peeks_at_no_tile() {
    let file = Arc::new(Recorded {
        bytes: MemBlob::new(jpeg_levels((1, 0), [0xff, 0x11])),
        metadata: std::sync::Mutex::new(Vec::new()),
    });
    let engine = golden_engine();
    let s = block_on(engine.open_as_local(Arc::new(RecordedDir(Arc::clone(&file))), "slide.svs"))
        .unwrap();
    file.metadata.lock().unwrap().clear();
    s.read(crate::ReadRequest::at_level(1, 0, 0, 64, 64))
        .unwrap();
    let rounds = file.metadata.lock().unwrap().clone();
    assert!(
        rounds.iter().flatten().all(|r| r.end - r.start > 2),
        "a tile's first bytes read while planning: {rounds:?}"
    );
    assert_eq!(rounds.len(), 1, "one round of tables: {rounds:?}");
}

/// `e` with the tile byte counts of `empty` set to 0.
fn with_empty(e: Vec<Ent>, n: usize, empty: &[usize]) -> Vec<Ent> {
    let mut counts = bytes_of(&e, 325);
    for &i in empty {
        counts[4 * i..4 * i + 4].copy_from_slice(&0u32.to_le_bytes());
    }
    with(
        e,
        Ent {
            tag: 325,
            typ: LONG,
            count: n as u64,
            val: Val::Bytes(counts),
        },
    )
}

/// Rebuilt tiles whose finer window leaves level 0 (right and bottom edges) or
/// covers a level-0 tile stored empty, against the golden tables, pixel for pixel: the alpha of
/// `Input::Read` must leave out exactly what the recorded RGBA reads left out.
#[test]
fn rebuilt_edge_tiles_match_the_golden_answers() {
    let mut w = W::classic();
    // level 0: 64 x 48, 4 x 3 tiles; tile 3 (right edge) and 5 stored empty
    let e0 = with_empty(
        with(w.rgb_tiled(64, 48, 16, px), w.ascii(270, APERIO)),
        12,
        &[3, 5],
    );
    // level 1: 32 x 24, 2 x 2 tiles; tile 3 (bottom right) stored empty too
    let e1 = with_empty(w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y)), 4, &[3]);
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    let (p, _dir) = write("edges.svs", &w.finish());
    golden_summary!("aperio", &p);
    let gold = golden!("aperio", &p).unwrap();
    let opened = engine().open(&p).unwrap();
    for (level, lw, lh) in [(0usize, 64u32, 48u32), (1, 32, 24)] {
        for (x, y, ww, hh) in [(0i64, 0i64, lw, lh), (-5, -3, lw + 9, lh + 7)] {
            let o = gold.read_region(level, x, y, ww, hh).unwrap();
            let n = opened
                .read(crate::ReadRequest::at_level(level, x, y, ww, hh))
                .unwrap();
            assert_eq!(
                o.data,
                n.as_bytes(),
                "level {level} window {x},{y} {ww}x{hh}"
            );
        }
    }
}

/// A finer level whose table is corrupt or unsupported carries nothing to the
/// coarser one (which reads on); an I/O error, a limit or a table not at hand yet fail it.
#[test]
fn a_broken_finer_table_carries_nothing_other_errors_fail() {
    use crate::core::{
        error::{CorruptKind, Error, Feature, Limit, corrupt, unsupported},
        plan::{Need, PlanError},
    };
    assert!(carries_nothing(&PlanError::Fail(corrupt(
        CorruptKind::Other,
        "a damaged table"
    ))));
    assert!(carries_nothing(&PlanError::Fail(unsupported(
        Container::Tiff,
        Feature::Layout("a table".into()),
    ))));
    assert!(!carries_nothing(&PlanError::Fail(Error::Io(
        std::io::Error::other("a read failed")
    ))));
    assert!(!carries_nothing(&PlanError::Fail(Error::LimitExceeded {
        limit: Limit::TileTableBytes,
        value: 2,
        max: 1,
    })));
    assert!(!carries_nothing(&PlanError::Need(Need {
        wants: Default::default()
    })));
}

/// The side ratio of two levels is rounded, not truncated. 1000 over 260 pixels is 3.85: ratio 4,
/// so finer tile 1 (pixels 256..512) is coarser pixels 64..128, coarser tile 1 of 64; truncated (3)
/// it would be pixels 85..171, tiles 1..2. 19955 over 4988 rounds to 4 as well.
#[test]
fn the_side_ratio_is_rounded() {
    assert_eq!(cover(1, 256, 1000, 260, 64), (1, 1));
    assert_eq!(cover(0, 256, 1000, 260, 64), (0, 0));
    assert_eq!(cover(3, 256, 1000, 260, 64), (3, 3));
    assert_eq!(cover(4, 256, 19955, 4988, 256), (1, 1));
}

/// A finer tile marks at most one coarser tile a side and its neighbour; one that
/// covers three coarser tiles a side (a crafted ratio, here 2 with coarser tiles of 48) marks
/// nothing: a crafted ratio would mark whole rows per tile.
#[test]
fn a_crafted_ratio_marks_no_coarser_tile() {
    let grid = |w: u64, h: u64, t: u32| Grid {
        extent: crate::core::geom::Extent { w, h },
        tile: crate::core::geom::Size { w: t, h: t },
        origin: crate::core::geom::Point::default(),
        clipped_edge: false,
    };
    let finer = HashSet::from([0u64]);
    // ratio 2: finer tile 0 (256 a side) is coarser pixels 0..128, tiles 0..=2 of 48
    let mut set = HashSet::new();
    mark_coarser(&finer, &grid(1024, 256, 256), &grid(512, 128, 48), &mut set);
    assert!(set.is_empty(), "{set:?}");
    // tiles of 64: two a side, marked
    mark_coarser(&finer, &grid(1024, 256, 256), &grid(512, 128, 64), &mut set);
    assert_eq!(set, HashSet::from([0, 1, 8, 9]));
}
