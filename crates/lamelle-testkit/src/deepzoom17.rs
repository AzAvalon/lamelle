//! The 17 Deep Zoom option sets, the tiles a check picks from a level, and the rebuilt Aperio
//! slides: the stored Deep Zoom replay reads them (`golden/deepzoom17/`).

use crate::tiff::{Ent, SHORT, Val, W};

/// One option set.
#[derive(Clone, Copy, Debug)]
pub struct Set {
    pub name: &'static str,
    pub tile: u32,
    pub overlap: u32,
    /// 0 the default `FinerWithin(0.01)`, 1 `Finer`, 2 `Closest`, 3 `FinerWithin(0.5)`
    pub selection: u8,
    /// 0 the default Lanczos3, 1 Nearest, 2 Bilinear, 3 Box
    pub filter: u8,
    pub rgba: bool,
    pub bounds: bool,
    pub reduced: bool,
    pub composed: bool,
}

/// The default set named `name`.
pub const fn set(name: &'static str) -> Set {
    Set {
        name,
        tile: 254,
        overlap: 0,
        selection: 0,
        filter: 0,
        rgba: false,
        bounds: false,
        reduced: false,
        composed: false,
    }
}

/// The 17 sets.
pub fn sets() -> Vec<Set> {
    vec![
        set("default"),
        Set {
            overlap: 1,
            selection: 1,
            ..set("osd")
        },
        Set {
            reduced: true,
            ..set("reduced")
        },
        Set {
            composed: true,
            ..set("composed")
        },
        Set {
            rgba: true,
            ..set("rgba")
        },
        Set {
            rgba: true,
            composed: true,
            ..set("rgba+composed")
        },
        Set {
            bounds: true,
            ..set("bounds")
        },
        Set {
            bounds: true,
            composed: true,
            ..set("bounds+composed")
        },
        Set {
            selection: 2,
            ..set("closest")
        },
        Set {
            selection: 3,
            reduced: true,
            ..set("within0.5+reduced")
        },
        Set {
            filter: 1,
            ..set("nearest")
        },
        Set {
            filter: 2,
            composed: true,
            ..set("bilinear+composed")
        },
        Set {
            filter: 3,
            reduced: true,
            ..set("box+reduced")
        },
        Set {
            tile: 255,
            overlap: 3,
            ..set("odd255/3")
        },
        Set {
            tile: 1000,
            overlap: 2,
            composed: true,
            ..set("1000/2+composed")
        },
        Set {
            reduced: true,
            composed: true,
            ..set("reduced+composed")
        },
        Set {
            rgba: true,
            reduced: true,
            ..set("rgba+reduced")
        },
    ]
}

/// The thumbnails a check reads, width by height.
pub const THUMBNAILS: [(u32, u32); 3] = [(500, 400), (1, 1), (3000, 3000)];

/// Tiles of a level of `cols` x `rows`: its corners, its middle, and `n` seeded ones, sorted.
/// `seed` moves on, so successive levels draw other tiles.
pub fn picks(cols: u64, rows: u64, seed: &mut u64, n: usize) -> Vec<(u64, u64)> {
    let mut v = vec![
        (0, 0),
        (cols - 1, rows - 1),
        (cols / 2, rows / 2),
        (cols - 1, 0),
        (0, rows - 1),
    ];
    let mut next = |m: u64| {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (*seed >> 33) % m
    };
    for _ in 0..n {
        let c = next(cols);
        let r = next(rows);
        v.push((c, r));
    }
    v.sort_unstable();
    v.dedup();
    v
}

/// The first seed of [`picks`] for a slide and set.
pub const SEED: u64 = 0x5eed;

/// The key of a tile in a stored table: set, level (two digits), column and row.
pub fn tile_key(set: &str, level: usize, col: u64, row: u64) -> String {
    format!("{set}/L{level:02}/{col},{row}")
}

/// The JPEG tiles of the corpus (`data/codec/jpeg420.bin`): 64 px, YCbCr 4:2:0.
pub fn jpeg_tiles() -> Vec<&'static [u8]> {
    let mut out = Vec::new();
    let mut rest: &'static [u8] = include_bytes!("../data/codec/jpeg420.bin");
    while rest.len() >= 4 {
        let (len, tail) = rest.split_at(4);
        let len = usize::try_from(u32::from_le_bytes([len[0], len[1], len[2], len[3]]))
            .unwrap_or(usize::MAX);
        if len > tail.len() {
            break;
        }
        let (r, tail) = tail.split_at(len);
        out.push(r);
        rest = tail;
    }
    out
}

/// An Aperio slide of 64 px JPEG tiles with `levels`, level `at` holding a tile stored empty at
/// `missing` and a tile whose JPEG marker the scanner overwrote at `overwritten`.
pub fn aperio_jpeg_at(at: usize, missing: u32, overwritten: u32, levels: &[(u32, u32)]) -> Vec<u8> {
    let tiles = jpeg_tiles();
    let mut broken = tiles[0].to_vec();
    broken[1] = 0x11;
    let mut w = W::classic();
    let ycbcr420 = Ent {
        tag: 530,
        typ: SHORT,
        count: 2,
        val: Val::Bytes([2u16, 2].iter().flat_map(|v| v.to_le_bytes()).collect()),
    };
    let mut entries = Vec::new();
    for (k, &(lw, lh)) in levels.iter().enumerate() {
        let (mut offs, mut counts) = (Vec::new(), Vec::new());
        for i in 0..lw.div_ceil(64) * lh.div_ceil(64) {
            let t: &[u8] = match (k, i) {
                (k, i) if k == at && i == missing => &[],
                (k, i) if k == at && i == overwritten => &broken,
                _ => tiles[usize::try_from(i).unwrap_or(0) % tiles.len()],
            };
            offs.push(if t.is_empty() { 0 } else { w.blob(t) });
            counts.push(u64::try_from(t.len()).unwrap_or(u64::MAX));
        }
        let mut e = vec![
            w.long(256, lw),
            w.long(257, lh),
            w.shorts(258, &[8, 8, 8]),
            w.short(259, 7),
            w.short(262, 6),
            w.short(277, 3),
            w.short(284, 1),
            w.long(322, 64),
            w.long(323, 64),
            w.offsets(324, &offs),
            w.offsets(325, &counts),
            ycbcr420.clone(),
        ];
        if k == 0 {
            e.push(w.ascii(270, "Aperio Image Library v1|AppMag = 20|MPP = 0.5"));
        }
        entries.push(e);
    }
    let dirs: Vec<u64> = entries.iter().map(|e| w.ifd(e)).collect();
    w.chain(&dirs);
    w.finish()
}

/// The rebuilt Aperio slides of the differential: name, the slide's bytes, and the seeded tiles
/// a level. Level 1 (or 0, `l0-*`) holds a tile stored empty and one whose marker was
/// overwritten (9999: none).
pub fn rebuilt_aperio() -> Vec<(&'static str, Vec<u8>, usize)> {
    let three = [(2048, 1024), (1024, 512), (256, 128)];
    let l0 = [(2048, 1024), (512, 256), (128, 64)];
    vec![
        ("missing-far", aperio_jpeg_at(1, 127, 0, &three), 4),
        ("missing-near", aperio_jpeg_at(1, 1, 40, &three), 4),
        ("l0-missing", aperio_jpeg_at(0, 40, 9999, &l0), 8),
        ("l0-missing-far", aperio_jpeg_at(0, 300, 9999, &l0), 8),
        ("l0-overwritten", aperio_jpeg_at(0, 9999, 40, &l0), 8),
    ]
}

/// The real slides of the differential: name and path under the test data, one a format.
pub const REAL: &[(&str, &str)] = &[
    ("aperio", "aperio/CMU-2.svs"),
    ("mirax", "fmt/mrxs0.mrxs"),
    ("isyntax", "isyntax/v1.isyntax"),
    ("dicom", "fmt/dcm0"),
    ("ndpi", "hamamatsu/OS-1.ndpi"),
    ("philips", "philips-tiff/Philips-2.tiff"),
    ("vms", "fmt/vms0/CMU.vms"),
    ("czi-zstd", "czi/Zeiss-5-SlidePreview-Zstd0.czi"),
    ("czi-jxr", "czi/Zeiss-5-JXR.czi"),
    ("strips", "tiff-strips-gen/rgb_pyramid_deflate.tif"),
    ("huron", "huron/Huron-1.tif"),
    ("argos", "argos/Argos-1.avs"),
    ("aperio-j2k", "aperio-j2k/JP2K-33003-1.svs"),
    ("leica", "fmt/scn0.scn"),
    ("bif", "fmt/bif-dp200.bif"),
    ("trestle", "trestle/CMU-1/CMU-1.tif"),
];
