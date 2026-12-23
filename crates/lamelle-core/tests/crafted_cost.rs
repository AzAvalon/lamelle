//! Files of a few KiB that ask a small read for billions of pixels: refused, and at once. And
//! real layouts that look like them, which are read.

use std::{io::Write, time::Instant};

use lamelle_core::{Engine, Error, Limit, ReadRequest, Slide};
use lamelle_testkit::{
    slides::TempDir,
    tiff::{Ent, W, with, write},
};

/// `n` bytes of `value`, deflated.
fn deflated(n: usize, value: u8) -> Vec<u8> {
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    z.write_all(&vec![value; n]).unwrap();
    z.finish().unwrap()
}

/// A deflated `w` x `h` RGB image of `n` tiles of `tile`, all naming one stream.
fn tiled(w: &mut W, size: (u32, u32), tile: (u32, u32), n: usize) -> Vec<Ent> {
    let stream = deflated(tile.0 as usize * tile.1 as usize * 3, 7);
    let at = w.blob(&stream);
    let mut e = with(w.rgb_tags(size.0, size.1), w.short(259, 8));
    e.extend([
        w.long(322, tile.0),
        w.long(323, tile.1),
        w.offsets(324, &vec![at; n]),
        w.offsets(325, &vec![stream.len() as u64; n]),
    ]);
    e
}

fn open(name: &str, bytes: &[u8]) -> (Slide, TempDir) {
    let (path, dir) = write(name, bytes);
    let engine = Engine::builder().threads(2).build().unwrap();
    (engine.open(&path).unwrap(), dir)
}

fn past_decode_pixels(e: &Error) -> bool {
    matches!(
        e.root(),
        Error::LimitExceeded {
            limit: Limit::DecodePixels,
            ..
        }
    )
}

/// 512 tiles of 1 x 2^21 pixels, all naming one deflate stream: a window of 512 x 512 meets every
/// tile, 2^30 pixels held at once, though each tile is within `decode_pixels` and the tiles are
/// side by side.
#[test]
fn a_read_over_thin_tiles_is_refused() {
    let mut w = W::classic();
    let e = tiled(&mut w, (512, 1 << 21), (1, 1 << 21), 512);
    let ifd = w.ifd(&e);
    w.chain(&[ifd]);
    let bytes = w.finish();
    assert!(bytes.len() < 32 << 10, "{} bytes", bytes.len());
    let (slide, _dir) = open("thin.tif", &bytes);
    let start = Instant::now();
    let e = slide
        .read(ReadRequest::at_level(0, 0, 0, 512, 512))
        .unwrap_err();
    assert!(past_decode_pixels(&e), "{e}");
    // nothing was decoded: one tile is 6 MB, all are 3 GB
    assert!(start.elapsed().as_secs() < 2, "{:?}", start.elapsed());
    // a window over a few of them is read
    let few = slide.read(ReadRequest::at_level(0, 0, 9, 4, 4)).unwrap();
    assert!(few.as_bytes().iter().all(|&v| v == 7));
}

/// The thin tiles again, read by several threads at once: wide windows are refused while they
/// hold claims on tiles that narrow windows wait for. The refusal stays with the wide read.
#[test]
fn a_refused_read_leaves_the_reads_waiting_for_it_unharmed() {
    let mut w = W::classic();
    let e = tiled(&mut w, (512, 1 << 21), (1, 1 << 21), 512);
    let ifd = w.ifd(&e);
    w.chain(&[ifd]);
    let (path, _dir) = write("shared.tif", &w.finish());
    // no tile stays in the cache: each narrow read claims its tiles again, or waits for them
    let engine = Engine::builder().threads(2).tile_cache(0).build().unwrap();
    let slide = engine.open(&path).unwrap();
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                for _ in 0..20 {
                    let wide = slide.read(ReadRequest::at_level(0, 0, 0, 512, 512));
                    let e = wide.unwrap_err();
                    assert!(past_decode_pixels(&e), "{e}");
                    assert!(!matches!(e, Error::Shared(_)), "{e:?}");
                }
            });
            s.spawn(|| {
                for y in 0..20 {
                    let few = slide.read(ReadRequest::at_level(0, 0, y, 2, 2)).unwrap();
                    assert!(few.as_bytes().iter().all(|&v| v == 7));
                }
            });
        }
    });
}

/// Tiles placed one by one (Trestle) are bounded as those of a grid: the long sides the file
/// gives its tiles allow a read nothing more.
#[test]
fn a_read_over_thin_placed_tiles_is_refused() {
    let mut w = W::classic();
    let mut e = tiled(&mut w, (512, 1 << 21), (1, 1 << 21), 512);
    e.extend([
        w.ascii(305, "MedScan"),
        w.ascii(270, "Objective Power=10;OverlapsXY=0 1"),
    ]);
    let ifd = w.ifd(&e);
    w.chain(&[ifd]);
    let (slide, _dir) = open("placed.tif", &w.finish());
    assert_eq!(slide.info().flavor, "trestle");
    let e = slide
        .read(ReadRequest::at_level(0, 0, 0, 512, 512))
        .unwrap_err();
    assert!(past_decode_pixels(&e), "{e}");
}

/// A slide stored in strips of one row, 65,536 pixels wide: a window meets 512 strips and
/// decodes 128 times its own pixels. It is a real layout, and is read.
#[test]
fn a_read_over_wide_strips_is_served() {
    let (width, height) = (65_536u32, 1024u32);
    let mut w = W::classic();
    let strips: Vec<Vec<u8>> = (0..height)
        .map(|y| deflated(width as usize * 3, y as u8))
        .collect();
    let at: Vec<u64> = strips.iter().map(|s| w.blob(s)).collect();
    let len: Vec<u64> = strips.iter().map(|s| s.len() as u64).collect();
    let mut e = with(w.rgb_tags(width, height), w.short(259, 8));
    e.extend([w.offsets(273, &at), w.long(278, 1), w.offsets(279, &len)]);
    let ifd = w.ifd(&e);
    w.chain(&[ifd]);
    let (slide, _dir) = open("strips.tif", &w.finish());
    let got = slide
        .read(ReadRequest::at_level(0, 30_000, 100, 512, 512))
        .unwrap();
    for (y, row) in got.as_bytes().chunks(512 * 3).enumerate() {
        assert!(row.iter().all(|&v| v == (100 + y) as u8), "row {y}");
    }
}

fn ome(images: &[(&str, u32, u32)]) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\"?><OME xmlns=\"http://www.openmicroscopy.org/Schemas/OME/2016-06\">",
    );
    for (i, (name, w, h)) in images.iter().enumerate() {
        xml.push_str(&format!(
            "<Image ID=\"Image:{i}\" Name=\"{name}\"><Pixels ID=\"Pixels:{i}\" \
             DimensionOrder=\"XYCZT\" Type=\"uint8\" SizeX=\"{w}\" SizeY=\"{h}\" SizeZ=\"1\" \
             SizeC=\"3\" SizeT=\"1\"><Channel ID=\"Channel:{i}:0\" SamplesPerPixel=\"3\"/>\
             <TiffData IFD=\"{i}\" PlaneCount=\"1\"/></Pixels></Image>"
        ));
    }
    xml.push_str("</OME>");
    xml
}

/// An OME-TIFF whose label is 16 x `16 * tiles` pixels in `tiles` tiles of `tile`, all naming one
/// stream.
fn labelled(tile: (u32, u32), tiles: u32) -> (Slide, TempDir) {
    let mut w = W::classic();
    let label = (16, tile.1 * tiles);
    let xml = ome(&[("main", 1 << 12, 1 << 12), ("label", label.0, label.1)]);
    let main = with(
        tiled(&mut w, (1 << 12, 1 << 12), (512, 512), 64),
        w.ascii(270, &xml),
    );
    let label = tiled(&mut w, label, tile, tiles as usize);
    let ifds = [w.ifd(&main), w.ifd(&label)];
    w.chain(&ifds);
    open("label.ome.tiff", &w.finish())
}

/// A label of 16 x 32,768 pixels in 2,048 tiles of 2^20 x 16: its chunks are decoded one at a
/// time, 2^35 pixels in all for an image of 2^19.
#[test]
fn a_costly_associated_image_is_refused() {
    let (slide, _dir) = labelled((1 << 20, 16), 2048);
    let start = Instant::now();
    let e = slide.read_associated("label").unwrap_err();
    assert!(past_decode_pixels(&e), "{e}");
    assert!(start.elapsed().as_secs() < 2, "{:?}", start.elapsed());
}

/// The same label in tiles of 256 x 16: padded to 16 times its pixels, and read.
#[test]
fn a_padded_associated_image_is_served() {
    let (slide, _dir) = labelled((256, 16), 2048);
    let label = slide.read_associated("label").unwrap();
    assert_eq!((label.width(), label.height()), (16, 32_768));
    assert!(label.as_bytes().iter().all(|&v| v == 7));
}
