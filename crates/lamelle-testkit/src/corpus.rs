//! The synthetic slides of the golden corpus: the fuzz seed slides (copied from `fuzz/seeds/`
//! when the corpus was recorded), and slides built here with the builders of this kit and the
//! codec tiles of `data/codec/`. Each is a fixed set of files, the same bytes on every run, so
//! a recording of it can be checked again by any reader.

use std::path::{Path, PathBuf};

use crate::{
    bundle::bundle_files,
    damage::wide_jpeg_tiles,
    dicom::{Bot, Dcm, EXPLICIT, IMPLICIT, RLE},
    slides::{
        CziBlock, Dir, MACRO_JPEG, StripDir, czi_bytes, czi_xml, ngr_bytes, ngr_sample, pixel,
        strip_tiff_bytes, tiff_bytes, tiff_dirs, tiff16_bytes, vmu_key,
    },
    tiff::{Ent, IFD, SHORT, Val, W, px, with},
};

/// One synthetic slide: its files, and the path to open among them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Synthetic {
    /// Its name in the corpus (`synthetic/<name>`).
    pub name: &'static str,
    /// The path to open, relative to the slide's directory: a file, or a directory for a DICOM
    /// series.
    pub open: String,
    /// The files (path relative to the slide's directory, bytes).
    pub files: Vec<(String, Vec<u8>)>,
}

impl Synthetic {
    fn one(name: &'static str, file: &str, bytes: Vec<u8>) -> Synthetic {
        Synthetic {
            name,
            open: file.into(),
            files: vec![(file.into(), bytes)],
        }
    }

    /// Writes the files under `dir` (which must exist) and returns the path to open.
    pub fn write_to(&self, dir: &Path) -> std::io::Result<PathBuf> {
        for (rel, bytes) in &self.files {
            let p = dir.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&p, bytes)?;
        }
        Ok(dir.join(&self.open))
    }
}

/// The single-file fuzz seeds: corpus name, file name, bytes.
const SEED_SLIDES: &[(&str, &str, &[u8])] = &[
    (
        "seed-aperio-jpeg",
        "aperio-jpeg.svs",
        include_bytes!("../data/seeds/slide/aperio-jpeg.svs"),
    ),
    (
        "seed-aperio",
        "aperio.svs",
        include_bytes!("../data/seeds/slide/aperio.svs"),
    ),
    (
        "seed-dicom",
        "dicom.dcm",
        include_bytes!("../data/seeds/slide/dicom.dcm"),
    ),
    (
        "seed-generic",
        "generic.tif",
        include_bytes!("../data/seeds/slide/generic.tif"),
    ),
    (
        "seed-leica",
        "leica.scn",
        include_bytes!("../data/seeds/slide/leica.scn"),
    ),
    (
        "seed-philips",
        "philips.tiff",
        include_bytes!("../data/seeds/slide/philips.tiff"),
    ),
    (
        "seed-strips",
        "strips.tif",
        include_bytes!("../data/seeds/slide/strips.tif"),
    ),
    (
        "seed-tiff16",
        "tiff16.tif",
        include_bytes!("../data/seeds/slide/tiff16.tif"),
    ),
    (
        "seed-trestle",
        "trestle.tif",
        include_bytes!("../data/seeds/slide/trestle.tif"),
    ),
    (
        "seed-ycbcr-tags",
        "ycbcr-tags.tif",
        include_bytes!("../data/seeds/slide/ycbcr-tags.tif"),
    ),
    (
        "seed-zeiss",
        "zeiss.czi",
        include_bytes!("../data/seeds/slide/zeiss.czi"),
    ),
];

/// The multi-file fuzz seeds, in the bundle layout: corpus name, bytes.
const SEED_BUNDLES: &[(&str, &[u8])] = &[
    (
        "seed-bundle-dicom",
        include_bytes!("../data/seeds/bundle/dicom"),
    ),
    (
        "seed-bundle-mrxs",
        include_bytes!("../data/seeds/bundle/mrxs"),
    ),
    (
        "seed-bundle-vms",
        include_bytes!("../data/seeds/bundle/vms"),
    ),
    (
        "seed-bundle-vmu",
        include_bytes!("../data/seeds/bundle/vmu"),
    ),
    (
        "seed-bundle-vsi",
        include_bytes!("../data/seeds/bundle/vsi"),
    ),
];

/// The TIFF vendors written by [`vendor_pyramid`].
#[derive(Clone, Copy, Debug)]
enum Vendor {
    Generic,
    Aperio,
    Huron,
    Philips,
    Trestle,
    Argos,
    /// The reduced levels are SubIFDs of the first.
    Ome,
}

/// A three-level pyramid of uncompressed 64 px tiles (600 x 400, 300 x 200, 150 x 100, each
/// level the pattern of the one before sampled every 2 pixels), with what makes `v`.
fn vendor_pyramid(v: Vendor) -> Vec<u8> {
    let mut w = W::classic();
    let mut e0 = w.rgb_tiled(600, 400, 64, px);
    let e1 = w.rgb_tiled(300, 200, 64, |x, y| px(2 * x, 2 * y));
    let e2 = w.rgb_tiled(150, 100, 64, |x, y| px(4 * x, 4 * y));
    let ome = r#"<?xml version="1.0" encoding="UTF-8"?><OME xmlns="http://www.openmicroscopy.org/Schemas/OME/2016-06" UUID="urn:uuid:1"><Image ID="Image:0" Name="slide"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="600" SizeY="400" SizeC="3" SizeZ="1" SizeT="1"><Channel ID="Channel:0:0" SamplesPerPixel="3"/><TiffData IFD="0" PlaneCount="1"/></Pixels></Image></OME>"#;
    let tags: Vec<Ent> = match v {
        Vendor::Generic => vec![],
        Vendor::Aperio => vec![w.ascii(270, "Aperio Image Library v1|AppMag = 20|MPP = 0.5")],
        Vendor::Huron => vec![w.ascii(271, "Huron Digital Pathology")],
        Vendor::Philips => vec![
            w.ascii(305, "Philips DP v1.0"),
            w.ascii(
                270,
                r#"<?xml version="1.0"?><DataObject ObjectType="DPUfsImport"></DataObject>"#,
            ),
        ],
        Vendor::Trestle => vec![
            w.ascii(305, "MedScan"),
            w.ascii(270, "Objective Power=20;OverlapsXY=0 0 0 0 0 0"),
        ],
        Vendor::Argos => vec![w.ascii(
            65000,
            "<Argos.Scan.Metadata><MinZ>0</MinZ><MaxZ>0</MaxZ></Argos.Scan.Metadata>",
        )],
        Vendor::Ome => vec![w.ascii(270, ome)],
    };
    for t in tags {
        e0 = with(e0, t);
    }
    if let Vendor::Ome = v {
        let (s1, s2) = (w.ifd(&e1), w.ifd(&e2));
        let subs = [s1, s2]
            .iter()
            .flat_map(|&s| w.u32b(u32::try_from(s).expect("classic offset")))
            .collect();
        let e0 = with(
            e0,
            Ent {
                tag: 330,
                typ: IFD,
                count: 2,
                val: Val::Bytes(subs),
            },
        );
        let d0 = w.ifd(&e0);
        w.set_first(d0);
    } else {
        let (d0, d1, d2) = (w.ifd(&e0), w.ifd(&e1), w.ifd(&e2));
        w.chain(&[d0, d1, d2]);
    }
    w.finish()
}

/// A BGR24 subblock of `w` x `h` stored pixels at level-0 (`x`, `y`), downsample `ds`, holding
/// a pattern of its position (`salt` tells blocks apart).
fn czi_block(x: i32, y: i32, (w, h): (u32, u32), ds: u32, scene: i32, salt: u8) -> CziBlock {
    let mut data = Vec::with_capacity((w * h * 3) as usize);
    for j in 0..h {
        for i in 0..w {
            let [r, g, b] = pixel(i64::from(i * 7 + u32::from(salt)), i64::from(j * 5));
            data.extend_from_slice(&[b, g, r]);
        }
    }
    CziBlock {
        pixel_type: 3,
        compression: 0,
        x,
        y,
        w,
        h,
        ds,
        scene: Some(scene),
        m: None,
        data,
    }
}

/// The codec tiles of `data/codec/` (written once by `data/codec/encode.py`): records of a
/// 4-byte little-endian length and that many bytes.
fn records(bytes: &'static [u8]) -> Vec<&'static [u8]> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (len, tail) = rest.split_at(4);
        let len = usize::try_from(u32::from_le_bytes(len.try_into().expect("4 bytes")))
            .expect("a length that fits");
        let (r, tail) = tail.split_at(len);
        out.push(r);
        rest = tail;
    }
    out
}

/// A pyramid of 64 px tiles coded with `compression`: `levels` (width, height) in order, the
/// tiles of every level row by row in `tiles`, `extra` entries on every level (and `first` on
/// level 0 only).
fn coded_tiff(
    levels: &[(u32, u32)],
    tiles: &[&[u8]],
    compression: u16,
    photometric: u16,
    extra: &[Ent],
    first: &[Ent],
) -> Vec<u8> {
    let mut w = W::classic();
    let mut tiles = tiles.iter();
    let mut dirs = Vec::new();
    let mut entries = Vec::new();
    for (k, &(lw, lh)) in levels.iter().enumerate() {
        let (mut offs, mut counts) = (Vec::new(), Vec::new());
        for _ in 0..lw.div_ceil(64) * lh.div_ceil(64) {
            let t = tiles.next().expect("a tile per grid cell");
            offs.push(w.blob(t));
            counts.push(t.len() as u64);
        }
        let mut e = vec![
            w.long(256, lw),
            w.long(257, lh),
            w.shorts(258, &[8, 8, 8]),
            w.short(259, compression),
            w.short(262, photometric),
            w.short(277, 3),
            w.short(284, 1),
            w.long(322, 64),
            w.long(323, 64),
            w.offsets(324, &offs),
            w.offsets(325, &counts),
        ];
        e.extend(extra.iter().cloned());
        if k == 0 {
            e.extend(first.iter().cloned());
        }
        entries.push(e);
    }
    for e in &entries {
        dirs.push(w.ifd(e));
    }
    w.chain(&dirs);
    w.finish()
}

/// An ASCII entry of `text`.
fn ascii(tag: u16, text: &str) -> Ent {
    W::classic().ascii(tag, text)
}

/// An UNDEFINED (7) entry of `bytes`.
fn undefined(tag: u16, bytes: &[u8]) -> Ent {
    Ent {
        tag,
        typ: 7,
        count: bytes.len() as u64,
        val: Val::Bytes(bytes.to_vec()),
    }
}

const APERIO: &str = "Aperio Image Library v1|AppMag = 20|MPP = 0.5";

/// Every synthetic slide of the corpus, in a fixed order.
pub fn synthetic() -> Vec<Synthetic> {
    let mut out = Vec::new();
    for &(name, file, bytes) in SEED_SLIDES {
        out.push(Synthetic::one(name, file, bytes.to_vec()));
    }
    for &(name, bytes) in SEED_BUNDLES {
        let (open, files) = bundle_files(bytes).expect("a seed bundle");
        out.push(Synthetic {
            name,
            open: open.into(),
            files,
        });
    }
    // TIFF: one level of partial edge tiles, the vendors, JPEG tiles, grey, planar, strips,
    // 16-bit samples
    out.push(Synthetic::one(
        "tiff-tiled",
        "grid.tif",
        tiff_bytes(1000, 700, 128),
    ));
    for (name, v) in [
        ("tiff-generic-pyramid", Vendor::Generic),
        ("tiff-aperio", Vendor::Aperio),
        ("tiff-huron", Vendor::Huron),
        ("tiff-philips", Vendor::Philips),
        ("tiff-trestle", Vendor::Trestle),
        ("tiff-argos", Vendor::Argos),
        ("tiff-ome", Vendor::Ome),
    ] {
        out.push(Synthetic::one(name, "slide.tif", vendor_pyramid(v)));
    }
    // JPEG and JPEG 2000 tiles (data/codec/)
    let ycbcr420 = Ent {
        tag: 530,
        typ: SHORT,
        count: 2,
        val: Val::Bytes([2u16, 2].iter().flat_map(|v| v.to_le_bytes()).collect()),
    };
    out.push(Synthetic::one(
        "tiff-jpeg420",
        "jpeg.tif",
        coded_tiff(
            &[(160, 100), (80, 50)],
            &records(include_bytes!("../data/codec/jpeg420.bin")),
            7,
            6,
            &[ycbcr420],
            &[],
        ),
    ));
    out.push(Synthetic::one(
        "tiff-jpeg444",
        "jpeg.tif",
        coded_tiff(
            &[(160, 100)],
            &records(include_bytes!("../data/codec/jpeg444.bin")),
            7,
            2,
            &[],
            &[],
        ),
    ));
    let tabled = records(include_bytes!("../data/codec/jpeg420-tables.bin"));
    out.push(Synthetic::one(
        "tiff-aperio-jpeg-tables",
        "slide.svs",
        coded_tiff(
            &[(160, 100)],
            &tabled[1..],
            7,
            2,
            &[undefined(347, tabled[0])],
            &[ascii(270, APERIO)],
        ),
    ));
    out.push(Synthetic::one(
        "tiff-aperio-j2k-ycc",
        "slide.svs",
        coded_tiff(
            &[(160, 100)],
            &records(include_bytes!("../data/codec/j2k-ycc.bin")),
            33003,
            2,
            &[],
            &[ascii(270, APERIO)],
        ),
    ));
    out.push(Synthetic::one(
        "tiff-aperio-j2k-rgb",
        "slide.svs",
        coded_tiff(
            &[(160, 100)],
            &records(include_bytes!("../data/codec/j2k-rgb.bin")),
            33005,
            2,
            &[],
            &[ascii(270, APERIO)],
        ),
    ));
    // a JPEG larger than its tile: refused
    out.push(Synthetic::one(
        "tiff-jpeg-wide",
        "wide.tif",
        wide_jpeg_tiles(MACRO_JPEG),
    ));
    out.push(Synthetic::one(
        "tiff-grey",
        "grey.tif",
        tiff_dirs(&[Dir {
            spp: 1,
            ..Dir::rgb(200, 150, 32, 1)
        }]),
    ));
    out.push(Synthetic::one(
        "tiff-planar",
        "planar.tif",
        tiff_dirs(&[Dir {
            planar: true,
            ..Dir::rgb(200, 150, 32, 1)
        }]),
    ));
    let main = StripDir {
        rows: Some(16),
        ..StripDir::new(600, 400)
    };
    let half = StripDir {
        rows: Some(7),
        subfile: Some(1),
        deflate: true,
        mark: 1,
        ..StripDir::new(300, 200)
    };
    let quarter = StripDir {
        subfile: Some(1),
        mark: 2,
        ..StripDir::new(150, 100)
    };
    let thumb = StripDir {
        subfile: Some(1),
        mark: 3,
        ..StripDir::new(100, 100)
    };
    let label = StripDir {
        mark: 4,
        ..StripDir::new(120, 80)
    };
    out.push(Synthetic::one(
        "tiff-strips-pyramid",
        "strips.tif",
        strip_tiff_bytes(&[main, thumb, half, label, quarter]),
    ));
    out.push(Synthetic::one(
        "tiff-strip-single",
        "strip.tif",
        strip_tiff_bytes(&[StripDir::new(2048, 1100)]),
    ));
    out.push(Synthetic::one(
        "tiff16-rgb-be",
        "rgb16.tif",
        tiff16_bytes(300, 200, 64, 3, 2, true),
    ));
    out.push(Synthetic::one(
        "tiff16-grey-le",
        "grey16.tif",
        tiff16_bytes(300, 200, 64, 1, 1, false),
    ));
    // DICOM: native, implicit VR, RLE with an offset table, sparse, a two-level series
    let level0 = Dcm {
        tile: (64, 64),
        total: (300, 200),
        frames: 20,
        ..Dcm::new(EXPLICIT)
    };
    out.push(Synthetic::one("dicom-native", "a.dcm", level0.bytes()));
    out.push(Synthetic::one(
        "dicom-implicit",
        "a.dcm",
        Dcm {
            ts: IMPLICIT,
            ..level0.clone()
        }
        .bytes(),
    ));
    out.push(Synthetic::one(
        "dicom-rle",
        "a.dcm",
        Dcm {
            bot: Bot::Right,
            ..Dcm {
                tile: (64, 64),
                total: (300, 200),
                frames: 20,
                ..Dcm::new(RLE)
            }
        }
        .bytes(),
    ));
    out.push(Synthetic::one(
        "dicom-sparse",
        "a.dcm",
        Dcm {
            frames: 3,
            positions: Some(vec![(1, 1), (5, 1), (5, 5)]),
            ..Dcm::new(EXPLICIT)
        }
        .bytes(),
    ));
    let level1 = Dcm {
        sop: "1.2.3.4.5.2".into(),
        tile: (64, 64),
        total: (150, 100),
        frames: 6,
        first: 20,
        ..Dcm::new(EXPLICIT)
    };
    out.push(Synthetic {
        name: "dicom-series",
        open: "d".into(),
        files: vec![
            ("d/1.dcm".into(), level0.bytes()),
            ("d/2.dcm".into(), level1.bytes()),
        ],
    });
    // CZI: two scenes in one coordinate space, a level of downsample 2 for each
    let blocks = [
        czi_block(-1000, 500, (24, 16), 1, 0, 1),
        czi_block(-984, 500, (24, 16), 1, 0, 2),
        czi_block(-900, 502, (20, 14), 1, 1, 3),
        czi_block(-1000, 500, (20, 8), 2, 0, 4),
        czi_block(-899, 502, (10, 7), 2, 1, 5),
    ];
    out.push(Synthetic::one(
        "czi-two-scenes",
        "slide.czi",
        czi_bytes(&blocks, &czi_xml(120, 16, Some(2)), &[]),
    ));
    // CZI: one JPEG XR subblock of the public Zeiss slide (the fuzz seed: sample width,
    // width and height as the fuzz target reads them, then the stream)
    let jxr: &[u8] = include_bytes!("../data/seeds/jpegxr-czi-390x393");
    let side = |at: usize| 1 + u32::from(u16::from_le_bytes([jxr[at], jxr[at + 1]])) % 2048;
    let (jw, jh) = (side(1), side(3));
    out.push(Synthetic::one(
        "czi-jxr",
        "slide.czi",
        czi_bytes(
            &[CziBlock {
                pixel_type: 3,
                compression: 4,
                x: 0,
                y: 0,
                w: jw,
                h: jh,
                ds: 1,
                scene: None,
                m: None,
                data: jxr[5..].to_vec(),
            }],
            &czi_xml(jw, jh, None),
            &[],
        ),
    ));
    // VMU: an image of three columns, a map, a macro
    out.push(Synthetic {
        name: "vmu-three-columns",
        open: "slide.vmu".into(),
        files: vec![
            (
                "slide.vmu".into(),
                vmu_key("img.ngr", "map.ngr", &[("MacroImage", "macro.jpg")]).into_bytes(),
            ),
            ("img.ngr".into(), ngr_bytes(48, 150, 16, ngr_sample)),
            (
                "map.ngr".into(),
                ngr_bytes(12, 38, 12, |x, y, c| ngr_sample(x + 1000, y, c)),
            ),
            ("macro.jpg".into(), MACRO_JPEG.to_vec()),
        ],
    });
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::synthetic;
    use crate::slides::TempDir;

    /// Two builds of the corpus are the same bytes; names are distinct; every slide writes.
    #[test]
    fn the_corpus_is_fixed() {
        let a = synthetic();
        assert_eq!(a, synthetic());
        let names: HashSet<_> = a.iter().map(|s| s.name).collect();
        assert_eq!(names.len(), a.len());
        let dir = TempDir::new("corpus");
        for s in &a {
            let d = dir.0.join(s.name);
            std::fs::create_dir(&d).unwrap();
            assert!(s.write_to(&d).unwrap().exists(), "{}", s.name);
        }
    }
}
