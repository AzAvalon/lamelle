//! The KFB driver on files written by the test kit (no real KFB file is public): levels,
//! pixels, associated images and properties, from a file, from memory and from a store; damaged
//! and truncated files are refused or read with errors, never a panic.

use std::sync::Arc;

use lamelle_testkit::{
    kfb::{KFB_MAGS, KFB_MISSING, KFB_SERIAL, KFB_TILE_RECORD, Kfb, KfbTile, kfb_grey, kfb_sample},
    restart::grey_jpeg,
    slides::TempDir,
};
use rstest::rstest;

use crate::{
    ByteSize, Container, Engine, Error, ErrorKind, Limit, Limits, Location, MemBlob, MemDir,
    OpenOptions, Slide, Vendor,
};

fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// `bytes` opened from memory as `s.kfb`, on `engine`, under `limits` when given.
fn open_in(engine: &Engine, bytes: Vec<u8>, limits: Option<Limits>) -> crate::Result<Slide> {
    let mut dir = MemDir::new();
    dir.insert("s.kfb", Arc::new(MemBlob::new(bytes))).unwrap();
    let loc = Location::Dir(Arc::new(dir), "s.kfb".into());
    match limits {
        Some(l) => engine.open_with(loc, OpenOptions::default().with_limits(l)),
        None => engine.open(loc),
    }
}

fn open(bytes: Vec<u8>) -> crate::Result<Slide> {
    open_in(&engine(), bytes, None)
}

/// The sample's level sizes, the duplicate 1 x 1 level left out.
const SIZES: [(u64, u64); 6] = [(40, 20), (20, 10), (10, 5), (5, 2), (2, 1), (1, 1)];

/// Every pixel of every level of `s` is the sample's: its grey where a tile is stored, white
/// where it is not.
fn check_pixels(s: &Slide) {
    for (level, &(w, h)) in SIZES.iter().enumerate() {
        let img = s
            .read(crate::ReadRequest::at_level(
                level, 0, 0, w as u32, h as u32,
            ))
            .unwrap_or_else(|e| panic!("level {level}: {e}"));
        let px = img.as_bytes();
        for y in 0..h as u32 {
            for x in 0..w as u32 {
                let missing = level == 0 && (x / 16 * 16, y / 16 * 16) == KFB_MISSING;
                let want = if missing {
                    255
                } else {
                    kfb_grey(level as u32, x, y)
                };
                let at = 3 * (y as usize * w as usize + x as usize);
                assert_eq!(
                    &px[at..at + 3],
                    &[want; 3],
                    "level {level} pixel ({x}, {y})"
                );
            }
        }
    }
}

#[test]
fn opens_the_sample() {
    let s = open(kfb_sample().bytes()).unwrap();
    let info = s.info();
    assert_eq!(info.container, Container::Kfb);
    assert_eq!(info.vendor, Some(Vendor::Kfbio));
    assert_eq!(info.flavor, "kfbio");
    assert_eq!(info.mpp, Some((0.5, 0.5)));
    assert_eq!(info.objective_power, Some(20.0));
    let sizes: Vec<(u64, u64)> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(sizes, SIZES);
    let l = &s.levels()[0];
    assert_eq!((l.downsample, l.tile_width, l.tile_height), (1.0, 16, 16));
    assert_eq!(s.levels()[1].downsample, 2.0);
    let p = s.properties();
    for (k, v) in [
        ("openslide.vendor", "kfbio"),
        ("openslide.mpp-x", "0.5"),
        ("openslide.mpp-y", "0.5"),
        ("openslide.objective-power", "20"),
        ("kfbio.version", "1.7"),
        ("kfbio.codec", "JPEG"),
        ("kfbio.tile_size", "16"),
        ("kfbio.tile_count", &kfb_sample().tiles.len().to_string()),
        ("kfbio.scan_unix_time", "1700000000"),
        ("kfbio.scanner_serial", KFB_SERIAL),
        ("kfbio.levels", "6"),
    ] {
        assert_eq!(p.get(k).map(String::as_str), Some(v), "{k}");
    }
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["label", "macro", "thumbnail"]);
}

#[test]
fn reads_every_level() {
    check_pixels(&open(kfb_sample().bytes()).unwrap());
}

/// The same slide from a file on disk, and with tile offsets kept as their low 32 bits.
#[test]
fn reads_from_a_file_and_with_wrapped_offsets() {
    let dir = TempDir::new("kfb");
    let p = dir.0.join("slide.kfb");
    std::fs::write(&p, kfb_sample().bytes()).unwrap();
    check_pixels(&engine().open(p.as_path()).unwrap());
    let wrapped = Kfb {
        wrapped_offsets: true,
        ..kfb_sample()
    };
    check_pixels(&open(wrapped.bytes()).unwrap());
}

/// Through an object store, as a remote file is read: the same levels and pixels.
#[cfg(feature = "object-store")]
#[test]
fn reads_from_a_store() {
    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    let engine = engine();
    let mem = Arc::new(InMemory::new());
    let path = ObjPath::from("slides/sample.kfb");
    crate::core::task::block_on(mem.put(&path, kfb_sample().bytes().into())).unwrap();
    let store: Arc<dyn ObjectStore> = mem;
    engine.remotes().with_client("mem://kfb", store).unwrap();
    let s = engine
        .open(Location::Url("mem://kfb/slides/sample.kfb".into()))
        .unwrap();
    assert_eq!(s.levels().len(), SIZES.len());
    check_pixels(&s);
    assert_eq!(s.read_associated("macro").unwrap().width(), 24);
}

#[test]
fn reads_the_associated_images() {
    let s = open(kfb_sample().bytes()).unwrap();
    for (name, w, h, grey) in [
        ("macro", 24, 16, None),
        ("label", 12, 8, Some(90)),
        ("thumbnail", 10, 5, Some(160)),
    ] {
        let img = s.read_associated(name).unwrap();
        assert_eq!((img.width(), img.height()), (w, h), "{name}");
        if let Some(g) = grey {
            assert!(img.as_bytes().iter().all(|&b| b == g), "{name}");
        }
    }
}

/// Images that are absent, or whose record is not an image, are left out; the slide opens.
#[test]
fn associated_images_left_out() {
    let none = Kfb {
        macro_jpeg: None,
        label: None,
        thumbnail: None,
        ..kfb_sample()
    };
    assert!(open(none.bytes()).unwrap().associated().is_empty());
    let k = kfb_sample();
    let mut b = k.bytes();
    // the label offset points at a tile record
    let index = u32::try_from(k.index_offset()).unwrap();
    b[0x38..0x3c].copy_from_slice(&index.to_le_bytes());
    let s = open(b).unwrap();
    let names: Vec<&str> = s.associated().iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["macro", "thumbnail"]);
}

/// Outside the level and in the missing tile: background.
#[test]
fn background_where_nothing_is_stored() {
    let s = open(kfb_sample().bytes()).unwrap();
    let img = s
        .read(crate::ReadRequest::at_level(0, -8, -8, 60, 40))
        .unwrap();
    let px = img.as_bytes();
    let at = |x: usize, y: usize| &px[3 * (y * 60 + x)..3 * (y * 60 + x) + 3];
    assert_eq!(at(0, 0), [255; 3]);
    assert_eq!(at(8 + 20, 8 + 5), [255; 3], "the missing tile");
    assert_eq!(at(8, 8), [kfb_grey(0, 0, 0); 3]);
    assert_eq!(at(59, 39), [255; 3]);
    // the level's own regions: level 0's tiles touch by an edge, one group
    let r = s.data_regions(0).unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!((r[0].x, r[0].y, r[0].width, r[0].height), (0, 0, 40, 20));
}

/// Two groups of tiles far apart give two regions, and the cells between are background.
#[test]
fn sparse_levels() {
    let tile = |x, y| KfbTile {
        mag: 20.0,
        x,
        y,
        w: 16,
        h: 16,
        jpeg: grey_jpeg(16, 16, |_, _| 50),
    };
    let k = Kfb {
        width: 160,
        height: 64,
        tiles: vec![tile(0, 0), tile(16, 0), tile(144, 48)],
        ..kfb_sample()
    };
    let s = open(k.bytes()).unwrap();
    assert_eq!((s.levels()[0].width, s.levels()[0].height), (160, 64));
    let r: Vec<_> = s
        .data_regions(0)
        .unwrap()
        .iter()
        .map(|r| (r.x, r.y, r.width, r.height))
        .collect();
    assert_eq!(r, [(0, 0, 32, 16), (144, 48, 16, 16)]);
    let img = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 160, 64))
        .unwrap();
    assert_eq!(&img.as_bytes()[..3], [50; 3]);
    assert_eq!(&img.as_bytes()[3 * 40..3 * 41], [255; 3]);
}

/// A level below level 0 is the extent of its tiles, as petunia-kfbio sizes it.
#[test]
fn a_level_is_the_extent_of_its_tiles() {
    let mut k = kfb_sample();
    k.tiles.retain(|t| !(t.mag == KFB_MAGS[1] && t.x == 16));
    let s = open(k.bytes()).unwrap();
    assert_eq!((s.levels()[1].width, s.levels()[1].height), (16, 10));
}

/// `e` is a refusal naming `what`.
fn refused(e: &Error, what: &str) {
    assert!(e.to_string().contains(what), "{e}");
    assert!(
        matches!(e.kind(), ErrorKind::BadInput | ErrorKind::Unsupported),
        "{e}"
    );
}

/// The file's bytes damaged (`index`: the offset of the tile index): what it is refused with.
#[rstest]
#[case::kfbf(|_, b: &mut Vec<u8>| b[4..8].copy_from_slice(b"KFBF"), "fluorescence")]
#[case::codec(|_, b: &mut Vec<u8>| b[0x20..0x24].copy_from_slice(b"J2K "), "J2K")]
#[case::no_width(|_, b: &mut Vec<u8>| b[0x18..0x1c].fill(0), "an image of 0 x 20")]
#[case::no_index(|_, b: &mut Vec<u8>| b[0x44..0x48].fill(0), "no tile index")]
#[case::index_past_the_end(|index, b: &mut Vec<u8>| b.truncate(index + 100), "past the end")]
#[case::index_offset_past_the_end(
    |_, b: &mut Vec<u8>| b[0x44..0x48].copy_from_slice(&u32::MAX.to_le_bytes()),
    "does not end before the thumbnail"
)]
#[case::unframed(
    |index, b: &mut Vec<u8>| b[index + 2 * KFB_TILE_RECORD + 60] = 0,
    "index entry 2 lacks its tags"
)]
#[case::tile_outside(
    |index, b: &mut Vec<u8>| b[index + 36..index + 40].copy_from_slice(&1000u32.to_le_bytes()),
    "not before it"
)]
#[case::nan(
    |index, b: &mut Vec<u8>| b[index + 20..index + 24].copy_from_slice(&f32::NAN.to_le_bytes()),
    "magnification NaN"
)]
#[case::fewer_tiles_than_the_index(
    |_, b: &mut Vec<u8>| b[0x10] -= 1,
    "but the thumbnail starts at"
)]
#[case::index_offset_past_4_gib(|_, b: &mut Vec<u8>| b[0x4a] = 1, "past 4 GiB")]
fn refuses_damaged_bytes(#[case] damage: fn(usize, &mut Vec<u8>), #[case] what: &str) {
    let k = kfb_sample();
    let mut b = k.bytes();
    damage(k.index_offset(), &mut b);
    refused(&open(b).err().expect("refused"), what);
}

/// The tile index made inconsistent: what the file is refused with.
#[rstest]
#[case::growing_level(
    |k: &mut Kfb| k.tiles.push(KfbTile {
        mag: 10.0, x: 32, y: 0, w: 16, h: 10, jpeg: grey_jpeg(16, 10, |_, _| 1),
    }),
    "a level of 48 x 10 after one of 40 x 20"
)]
#[case::empty_tile(|k: &mut Kfb| k.tiles[1].w = 0, "0 x 16 pixels")]
fn refuses_inconsistent_indices(#[case] change: fn(&mut Kfb), #[case] what: &str) {
    let mut k = kfb_sample();
    change(&mut k);
    refused(&open(k.bytes()).err().expect("refused"), what);
}

/// Level 0 must cover the head's size exactly: tiles past it, or short of it, fail the open.
#[rstest]
#[case::past((30, 12), "the head states 30 x 12, but the level-0 tiles cover 40 x 20")]
#[case::short((48, 20), "the head states 48 x 20, but the level-0 tiles cover 40 x 20")]
fn level_0_must_match_the_head(#[case] (w, h): (u32, u32), #[case] what: &str) {
    let mut b = kfb_sample().bytes();
    b[0x18..0x1c].copy_from_slice(&w.to_le_bytes());
    b[0x14..0x18].copy_from_slice(&h.to_le_bytes());
    refused(&open(b).err().expect("refused"), what);
}

/// One cell stated twice: the last entry is read.
#[test]
fn a_cell_stated_twice_keeps_the_last() {
    let mut k = kfb_sample();
    let mut again = k.tiles[0].clone();
    again.jpeg = grey_jpeg(16, 16, |_, _| 7);
    k.tiles.push(again);
    let s = open(k.bytes()).unwrap();
    let img = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 16, 16))
        .unwrap();
    assert!(img.as_bytes().iter().all(|&b| b == 7));
    assert_eq!(s.levels().len(), SIZES.len());
}

/// A tile off the grid of its level: the level places its tiles where they say.
#[test]
fn tiles_off_the_grid_are_placed() {
    let mut k = kfb_sample();
    let t = k
        .tiles
        .iter_mut()
        .find(|t| t.mag == 20.0 && (t.x, t.y) == (32, 0))
        .unwrap();
    t.x = 20;
    let s = open(k.bytes()).unwrap();
    let img = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 20))
        .unwrap();
    let px = |x: usize, y: usize| img.as_bytes()[3 * (y * 40 + x)];
    assert_eq!(px(20, 0), kfb_grey(0, 32, 0), "the moved tile");
    assert_eq!(px(30, 3), 255, "where it was not");
    assert_eq!(px(0, 0), kfb_grey(0, 0, 0));
    assert_eq!(px(39, 19), kfb_grey(0, 39, 19));
}

/// A head tile side the tiles do not sit on: the grid takes the largest tile's side.
#[test]
fn grid_side_from_the_tiles() {
    for side in [0, 24, 64] {
        let k = Kfb {
            tile_size: side,
            ..kfb_sample()
        };
        let s = open(k.bytes()).unwrap();
        assert_eq!(s.levels()[0].tile_width, 16, "head side {side}");
        check_pixels(&s);
    }
}

/// An edge tile whose JPEG is a whole cell, larger than its entry: read, cut at the edge.
#[test]
fn a_jpeg_larger_than_its_entry() {
    let mut k = kfb_sample();
    let t = k
        .tiles
        .iter_mut()
        .find(|t| t.mag == 20.0 && t.x == 32 && t.y == 0)
        .unwrap();
    assert_eq!(t.w, 8);
    t.jpeg = grey_jpeg(16, 16, |mx, my| kfb_grey(0, 32 + 8 * mx, 8 * my));
    check_pixels(&open(k.bytes()).unwrap());
}

/// Offset fields with anything in their high half, or a mix of 32- and 64-bit entries, in a
/// file below 4 GiB: the low half gives the offset.
#[test]
fn offset_high_halves_are_ignored_below_4_gib() {
    let k = kfb_sample();
    let mut b = k.bytes();
    for n in 0..k.tiles.len() {
        let at = k.index_offset() + n * KFB_TILE_RECORD + 40;
        let high = match n % 3 {
            0 => 0u32,
            1 => 0xffff_ffff,
            _ => 0x0bad_f00d ^ n as u32,
        };
        b[at..at + 4].copy_from_slice(&high.to_le_bytes());
    }
    check_pixels(&open(b).unwrap());
}

/// An open through an object store: one request for the head, one batch for the index and
/// the image records, one per associated image for its JPEG header, at most.
#[cfg(feature = "object-store")]
#[test]
fn an_open_from_a_store_makes_few_requests() {
    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    // 8 MiB between the head and the tiles: the head and the index are far apart
    let k = Kfb {
        gap: 8 << 20,
        ..kfb_sample()
    };
    let engine = engine();
    let mem = Arc::new(InMemory::new());
    let path = ObjPath::from("s/big.kfb");
    crate::core::task::block_on(mem.put(&path, k.bytes().into())).unwrap();
    let store: Arc<dyn ObjectStore> = mem;
    engine
        .remotes()
        .with_client("mem://kfb-requests", store)
        .unwrap();
    let s = engine
        .open(Location::Url("mem://kfb-requests/s/big.kfb".into()))
        .unwrap();
    let requests = engine.stats().store.unwrap().requests;
    let most = 2 + s.associated().len() as u64;
    eprintln!("open: {requests} requests");
    assert!(requests <= most, "{requests} requests, {most} at most");
    check_pixels(&s);
}

/// A file declaring billions of tiles fails on the table budget before anything is read.
#[test]
fn a_huge_tile_count_fails_on_the_limit() {
    let mut b = kfb_sample().bytes();
    b[0x10..0x14].copy_from_slice(&u32::MAX.to_le_bytes());
    let e = open(b).err().unwrap();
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
    let tight = Limits {
        tile_table_bytes: ByteSize::kib(1),
        ..Limits::DEFAULT
    };
    let e = open_in(&engine(), kfb_sample().bytes(), Some(tight))
        .err()
        .unwrap();
    assert!(matches!(e, Error::LimitExceeded { .. }), "{e}");
}

/// A tile whose JPEG is damaged fails the reads that need it, and only those.
#[test]
fn a_damaged_tile_fails_its_reads() {
    let mut k = kfb_sample();
    k.tiles[0].jpeg = vec![0xff, 0xd8, 0xff, 0x00, 1, 2, 3];
    let s = open(k.bytes()).unwrap();
    assert!(s.read(crate::ReadRequest::at_level(0, 0, 0, 8, 8)).is_err());
    assert!(s.read(crate::ReadRequest::at_level(0, 32, 0, 8, 8)).is_ok());
}

/// Every prefix of the file, and the file with each byte of its header and index changed:
/// opened or refused, read or failed, never a panic or an internal error.
#[test]
fn truncated_and_flipped_files_never_panic() {
    let engine = engine();
    let full = kfb_sample().bytes();
    let check = |b: Vec<u8>| {
        if let Ok(s) = open_in(&engine, b, None) {
            for (i, l) in s.levels().iter().enumerate() {
                // a damaged entry may make a level huge: windows at its corners
                let (w, h) = (l.width as i64, l.height as i64);
                for (x, y) in [(-3, -3), (w - 50, h - 50)] {
                    let r = s.read(crate::ReadRequest::at_level(i, x, y, 64, 64));
                    assert!(r.map_or_else(|e| e.kind() != ErrorKind::Internal, |_| true));
                }
                let _ = s.data_regions(i);
            }
            for a in s.associated() {
                let r = s.read_associated(&a.name);
                assert!(r.map_or_else(|e| e.kind() != ErrorKind::Internal, |_| true));
            }
        }
    };
    let step = if cfg!(miri) { 97 } else { 7 };
    for len in (0..full.len()).step_by(step) {
        check(full[..len].to_vec());
    }
    let index = kfb_sample().index_offset();
    let picked = (0..0x60).chain(index..full.len());
    for at in picked.step_by(if cfg!(miri) { 61 } else { 3 }) {
        for v in [0x00, 0xff, full[at] ^ 0x80] {
            let mut b = full.clone();
            b[at] = v;
            check(b);
        }
    }
}

/// A tile longer than `tile_bytes` fails the reads that need it: it is not background.
#[test]
fn a_tile_past_the_limit_fails_its_reads() {
    let mut k = kfb_sample();
    let max = k.tiles.iter().map(|t| t.jpeg.len()).max().unwrap() as u64;
    // bytes after the end of the JPEG image, which a decoder ignores
    k.tiles[0].jpeg.resize(max as usize + 1, 0);
    let limits = Limits {
        tile_bytes: ByteSize::bytes(max),
        ..Limits::DEFAULT
    };
    let s = open_in(&engine(), k.bytes(), Some(limits)).unwrap();
    let e = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 8, 8))
        .unwrap_err();
    assert!(
        matches!(
            e.root(),
            Error::LimitExceeded {
                limit: Limit::TileBytes,
                ..
            }
        ),
        "{e}"
    );
    assert!(s.read(crate::ReadRequest::at_level(0, 32, 0, 8, 8)).is_ok());
}

/// The KFB fuzz seed: the sample.
#[cfg(feature = "fuzzing")]
#[test]
#[ignore = "writes the fuzz seeds: LAMELLE_FUZZ_SEEDS=<dir>"]
fn write_fuzz_seed() {
    crate::fuzzing::write_fuzz_seed("kfb", "sample.kfb", &kfb_sample().bytes());
}

/// 256 tiles of 1 x 1 pixel by their entries, each a JPEG of 2048 x 2040, a whole cell: a
/// decode gives the stream's pixels, not the entry's, and 2^30 of them are refused.
#[test]
fn tiles_whose_jpegs_are_far_larger_than_their_entries_are_bounded() {
    let jpeg = grey_jpeg(2048, 2040, |_, _| 7);
    let tile = |x: u32, y: u32, w: u32, h: u32| KfbTile {
        mag: 20.0,
        x,
        y,
        w,
        h,
        jpeg: jpeg.clone(),
    };
    let mut tiles: Vec<KfbTile> = (0..256).map(|x| tile(x, 1, 1, 1)).collect();
    tiles.push(tile(2048, 0, 2048, 2040));
    let k = Kfb {
        width: 4096,
        height: 2040,
        tile_size: 2048,
        tiles,
        ..kfb_sample()
    };
    let s = open(k.bytes()).unwrap();
    let e = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 256, 256))
        .unwrap_err();
    assert!(
        matches!(
            e.root(),
            Error::LimitExceeded {
                limit: Limit::DecodePixels,
                ..
            }
        ),
        "{e}"
    );
    let few = s.read(crate::ReadRequest::at_level(0, 0, 0, 4, 4)).unwrap();
    assert_eq!(few.as_bytes().len(), 48);
}
