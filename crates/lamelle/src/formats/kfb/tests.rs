//! The KFB driver on files written by the test kit (no real KFB file is public): levels,
//! pixels, associated images and properties, from a file, from memory and from a store; damaged
//! and truncated files are refused or read with errors, never a panic.

use std::sync::Arc;

use lamelle_testkit::{
    kfb::{KFB_MAGS, KFB_MISSING, KFB_TILE_RECORD, Kfb, KfbTile, kfb_grey, kfb_sample},
    restart::grey_jpeg,
    slides::TempDir,
};
use rstest::rstest;

use crate::{
    Container, Engine, Error, ErrorKind, Limit, Limits, Location, MemBlob, MemDir, OpenOptions,
    Region, Slide, Vendor,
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
        Some(l) => engine.open_with(loc, OpenOptions::default().limits(l)),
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
            .read(Region::level(level, 0, 0, w as u32, h as u32))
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
        ("kfbio.tile-size", "16"),
        ("kfbio.tile-count", &kfb_sample().tiles.len().to_string()),
        ("kfbio.scan-time", "1700000000"),
        ("kfbio.scan-seconds", "95"),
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
    let p = dir.0.join("slide.kfbf");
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
    let img = s.read(Region::level(0, -8, -8, 60, 40)).unwrap();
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
    let img = s.read(Region::level(0, 0, 0, 160, 64)).unwrap();
    assert_eq!(&img.as_bytes()[..3], [50; 3]);
    assert_eq!(&img.as_bytes()[3 * 40..3 * 41], [255; 3]);
}

/// A level whose tiles stop short of its edge (its last column is background) keeps the size
/// the header implies.
#[test]
fn a_level_without_its_last_column() {
    let mut k = kfb_sample();
    k.tiles.retain(|t| !(t.mag == KFB_MAGS[1] && t.x == 16));
    let s = open(k.bytes()).unwrap();
    assert_eq!((s.levels()[1].width, s.levels()[1].height), (20, 10));
    let img = s.read(Region::level(1, 0, 0, 20, 10)).unwrap();
    assert_eq!(&img.as_bytes()[3 * 19..3 * 20], [255; 3]);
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
    "past the end"
)]
#[case::unframed(
    |index, b: &mut Vec<u8>| b[index + 2 * KFB_TILE_RECORD + 60] = 0,
    "tile record 2 is not framed"
)]
#[case::tile_outside(
    |index, b: &mut Vec<u8>| b[index + 36..index + 44].copy_from_slice(&(1i64 << 40).to_le_bytes()),
    "outside the file"
)]
#[case::nan(
    |index, b: &mut Vec<u8>| b[index + 20..index + 24].copy_from_slice(&f32::NAN.to_le_bytes()),
    "magnification NaN"
)]
#[case::past_the_header_width(
    |_, b: &mut Vec<u8>| b[0x18..0x1c].copy_from_slice(&30u32.to_le_bytes()),
    "past the image's 30 x 20"
)]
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
#[case::many_levels(
    |k: &mut Kfb| {
        let t = k.tiles[k.tiles.len() - 1].clone();
        k.tiles.extend((0..50).map(|i| KfbTile { mag: 0.1 / (i as f32 + 1.0), ..t.clone() }));
    },
    "magnifications in the index"
)]
#[case::off_grid(|k: &mut Kfb| k.tiles[1].x = 20, "tiles off a grid")]
#[case::empty_tile(|k: &mut Kfb| k.tiles[1].w = 0, "of 0 x 16")]
fn refuses_inconsistent_indices(#[case] change: fn(&mut Kfb), #[case] what: &str) {
    let mut k = kfb_sample();
    change(&mut k);
    refused(&open(k.bytes()).err().expect("refused"), what);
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
        tile_table_bytes: 1024,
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
    assert!(s.read(Region::level(0, 0, 0, 8, 8)).is_err());
    assert!(s.read(Region::level(0, 32, 0, 8, 8)).is_ok());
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
                let (w, h) = (l.width as u32, l.height as u32);
                let r = s.read(Region::level(i, -3, -3, w + 6, h + 6));
                assert!(r.map_or_else(|e| e.kind() != ErrorKind::Internal, |_| true));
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

/// The KFB fuzz seed: the sample.
#[cfg(feature = "fuzzing")]
#[test]
#[ignore = "writes the fuzz seeds: LAMELLE_FUZZ_SEEDS=<dir>"]
fn write_fuzz_seed() {
    crate::fuzzing::write_fuzz_seed("kfb", "sample.kfb", &kfb_sample().bytes());
}
