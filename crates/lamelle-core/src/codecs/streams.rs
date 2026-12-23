//! The codec streams of the codec golden tests: JPEG, JPEG 2000, TIFF samples, DICOM RLE and CZI
//! subblocks, each wrapped in a one-tile slide, and decoded here through [`CodecSet`] with the
//! codec the format's driver lists. What the recorded decode gave is stored in
//! `golden/codecs/pure-rust.json` of the test kit (the golden table);
//! [`the_codecs_decode_as_recorded`] compares against it.

use std::sync::Arc;

use bytes::Bytes;
use lamelle_testkit::{
    dicom::{Dcm, EXPLICIT, RLE},
    golden::{
        Build,
        table::{Table, error, pixels},
    },
    slides::{CziBlock, czi_bytes, czi_xml},
    tiff::{Ent, Val, W},
};

use crate::core::{
    buf::BufPool,
    chunk::Chunk,
    error::ChunkAt,
    geom::Size,
    limits::Limits,
    pixel::SampleLayout,
    source::{
        Codec, DecodeCx, DecodeReq, Decoders, FrameRule, J2kColor, JpegColor, RawLayout,
        SampleSpec, Samples, Ycbcr,
    },
};

use super::CodecSet;

/// One stream to compare: the file holding it, the area of its level it covers, and how this
/// module decodes it.
pub(super) struct Case {
    pub(super) name: String,
    pub(super) file: (&'static str, Vec<u8>),
    /// Left, top, width, height of the stream's area, cut to the level.
    pub(super) area: (u32, u32, u32, u32),
    pub(super) codec: Codec,
    pub(super) data: Vec<u8>,
    pub(super) expect: Size,
}

/// What a side made of a case: the pixels of the area, or the error's text.
pub(super) type Outcome = Result<Vec<u8>, String>;

pub(super) fn new_side(set: &CodecSet, case: &Case) -> Outcome {
    let bufs = BufPool::new(0);
    let limits = Limits::DEFAULT;
    let cx = DecodeCx {
        bufs: &bufs,
        limits: &limits,
    };
    let req = DecodeReq {
        region: None,
        reduce: 0,
        expect: case.expect,
        at: ChunkAt {
            image: 0,
            level: 0,
            index: 0,
        },
    };
    let parts = [Bytes::from(case.data.clone())];
    let chunk = set
        .decode(&case.codec, &parts, &req, &cx)
        .map_err(|e| e.to_string())?;
    let Chunk::U8 { size, data, .. } = chunk else {
        return Err("not an RGB8 chunk".into());
    };
    // the part inside the level, as a read paints it
    let (_, _, w, h) = case.area;
    let row = size.w as usize * 3;
    if size.w < w || size.h < h {
        return Err(format!(
            "a {}x{} chunk for an area of {w}x{h}",
            size.w, size.h
        ));
    }
    Ok(data
        .chunks_exact(row)
        .take(h as usize)
        .flat_map(|r| &r[..w as usize * 3])
        .copied()
        .collect())
}

/// The records of a codec tile file of the test kit: a 4-byte little-endian length, then the
/// bytes.
pub(in crate::codecs) fn records(mut rest: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while let Some((len, tail)) = rest.split_first_chunk::<4>() {
        let (r, tail) = tail.split_at(u32::from_le_bytes(*len) as usize);
        out.push(r.to_vec());
        rest = tail;
    }
    out
}

/// A TIFF of one level, `w` x `h` pixels of one `t` tile holding `tile`, with `tags`.
fn one_tile_tiff(
    w: u32,
    h: u32,
    t: (u32, u32),
    big_endian: bool,
    tags: &dyn Fn(&mut W) -> Vec<Ent>,
    tile: &[u8],
) -> Vec<u8> {
    let mut wr = W::new(big_endian, false);
    let at = wr.blob(tile);
    let mut e = vec![
        wr.long(256, w),
        wr.long(257, h),
        wr.long(322, t.0),
        wr.long(323, t.1),
        wr.offsets(324, &[at]),
        wr.offsets(325, &[tile.len() as u64]),
    ];
    e.extend(tags(&mut wr));
    let d = wr.ifd(&e);
    wr.set_first(d);
    wr.finish()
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

/// A TIFF tile case: the tile at the origin of a level of `w` x `h`, of `tw` x `th` tiles.
fn tiff_case(
    name: String,
    (w, h, tw, th): (u32, u32, u32, u32),
    big_endian: bool,
    tags: &dyn Fn(&mut W) -> Vec<Ent>,
    tile: &[u8],
    codec: Codec,
) -> Case {
    Case {
        name,
        file: (
            "s.tif",
            one_tile_tiff(w, h, (tw, th), big_endian, tags, tile),
        ),
        area: (0, 0, w.min(tw), h.min(th)),
        codec,
        data: tile.to_vec(),
        expect: Size { w: tw, h: th },
    }
}

fn jpeg_codec(tables: Option<&[u8]>, photometric: u16, (tw, th): (u32, u32)) -> Codec {
    Codec::Jpeg {
        tables: tables.map(Bytes::copy_from_slice),
        color: match photometric {
            2 => JpegColor::Rgb,
            6 => JpegColor::YCbCr,
            _ => JpegColor::Auto,
        },
        invert: photometric == 0,
        frame: FrameRule::Within(Size { w: tw, h: th }),
        overwritten_absent: false,
    }
}

/// JPEG tiles of TIFF: the test kit's 4:2:0, 4:4:4 and abbreviated tiles and its macro image, at
/// every photometric a TIFF JPEG may have, in a level that cuts them or not.
fn jpeg_cases() -> Vec<Case> {
    let kit = |b: &[u8]| records(b);
    let mut streams: Vec<(String, Vec<u8>, (u32, u32))> = Vec::new();
    for (k, s) in kit(include_bytes!(
        "../../../lamelle-testkit/data/codec/jpeg420.bin"
    ))
    .into_iter()
    .enumerate()
    {
        streams.push((format!("jpeg420/{k}"), s, (64, 64)));
    }
    for (k, s) in kit(include_bytes!(
        "../../../lamelle-testkit/data/codec/jpeg444.bin"
    ))
    .into_iter()
    .enumerate()
    {
        streams.push((format!("jpeg444/{k}"), s, (64, 64)));
    }
    streams.push((
        "macro-24x16".into(),
        include_bytes!("../../../lamelle-testkit/data/macro-24x16.jpg").to_vec(),
        (24, 16),
    ));
    let mut cases = Vec::new();
    for (name, s, t) in &streams {
        let t = *t;
        for photometric in [6u16, 2, 1, 0] {
            for (w, h) in [t, (t.0 - 3, t.1 - 5)] {
                let tags = |wr: &mut W| {
                    vec![
                        wr.short(259, 7),
                        wr.short(262, photometric),
                        wr.short(277, 3),
                        wr.shorts(258, &[8, 8, 8]),
                    ]
                };
                cases.push(tiff_case(
                    format!("{name} photometric {photometric} {w}x{h}"),
                    (w, h, t.0, t.1),
                    false,
                    &tags,
                    s,
                    jpeg_codec(None, photometric, t),
                ));
            }
        }
    }
    // abbreviated streams and the shared tables, as TIFF keeps them
    let abbreviated = kit(include_bytes!(
        "../../../lamelle-testkit/data/codec/jpeg420-tables.bin"
    ));
    let (tables, tiles) = abbreviated.split_first().unwrap();
    for (k, s) in tiles.iter().enumerate() {
        let tags = |wr: &mut W| {
            vec![
                wr.short(259, 7),
                wr.short(262, 6),
                wr.short(277, 3),
                wr.shorts(258, &[8, 8, 8]),
                undefined(347, tables),
            ]
        };
        cases.push(tiff_case(
            format!("jpeg420-tables/{k}"),
            (64, 64, 64, 64),
            false,
            &tags,
            s,
            jpeg_codec(Some(tables), 6, (64, 64)),
        ));
    }
    cases
}

/// JPEG 2000 tiles of TIFF (Aperio 33003, YCbCr without a colour transform, and 33005): the test
/// kit's tiles and the fuzz seeds' codestreams and JP2 file.
fn j2k_cases() -> Vec<Case> {
    let mut streams: Vec<(String, Vec<u8>)> = Vec::new();
    for (k, s) in records(include_bytes!(
        "../../../lamelle-testkit/data/codec/j2k-ycc.bin"
    ))
    .into_iter()
    .enumerate()
    {
        streams.push((format!("j2k-ycc/{k}"), s));
    }
    for (k, s) in records(include_bytes!(
        "../../../lamelle-testkit/data/codec/j2k-rgb.bin"
    ))
    .into_iter()
    .enumerate()
    {
        streams.push((format!("j2k-rgb/{k}"), s));
    }
    for (name, s) in [
        (
            "seed codestream-rgb",
            &include_bytes!("../../fuzz/seeds/j2k/codestream-rgb")[1..],
        ),
        (
            "seed codestream-ycc",
            &include_bytes!("../../fuzz/seeds/j2k/codestream-ycc")[1..],
        ),
        ("seed jp2", &include_bytes!("../../fuzz/seeds/j2k/jp2")[1..]),
        (
            "seed tiled",
            &include_bytes!("../../fuzz/seeds/j2k/tiled")[1..],
        ),
    ] {
        streams.push((name.into(), s.to_vec()));
    }
    let mut cases = Vec::new();
    for (name, s) in &streams {
        // the codestream's own size: the tile side, and a level that cuts it
        let Some((w, h)) = super::j2k::size(s) else {
            continue;
        };
        let (w, h) = (w as u32, h as u32);
        for compression in [33003u16, 33005] {
            for (lw, lh) in [
                (w, h),
                (w.saturating_sub(3).max(1), h.saturating_sub(2).max(1)),
            ] {
                let tags = |wr: &mut W| {
                    vec![
                        wr.short(259, compression),
                        wr.short(262, 2),
                        wr.short(277, 3),
                        wr.shorts(258, &[8, 8, 8]),
                    ]
                };
                let codec = Codec::J2k {
                    color: if compression == 33003 {
                        J2kColor::YCbCr
                    } else {
                        J2kColor::Rgb
                    },
                    frame: FrameRule::Within(Size { w, h }),
                };
                cases.push(tiff_case(
                    format!("{name} compression {compression} {lw}x{lh}"),
                    (lw, lh, w, h),
                    false,
                    &tags,
                    s,
                    codec,
                ));
            }
        }
    }
    cases
}

/// TIFF sample codecs: every compression, 8 and 16 bits in both byte orders, grey, RGB and
/// RGBA, predictor 2, YCbCr data units, white-is-zero.
fn sample_cases() -> Vec<Case> {
    let t = 16u32;
    let mut cases = Vec::new();
    // (samples a pixel, bits, photometric, predictor, subsampling)
    let layouts: &[(u16, u16, u16, u16, [u16; 2])] = &[
        (3, 8, 2, 1, [2, 2]),
        (3, 8, 2, 2, [2, 2]),
        (1, 8, 1, 1, [2, 2]),
        (1, 8, 0, 2, [2, 2]),
        (4, 8, 2, 1, [2, 2]),
        (3, 16, 2, 1, [2, 2]),
        (3, 16, 2, 2, [2, 2]),
        (1, 16, 1, 2, [2, 2]),
        (3, 8, 6, 1, [2, 2]),
        (3, 8, 6, 1, [2, 1]),
        (3, 8, 6, 1, [4, 2]),
        (3, 8, 6, 1, [1, 1]),
    ];
    for &(spp, bits, photometric, predictor, sub) in layouts {
        let samples = Samples {
            per_pixel: spp,
            bits,
            predictor,
            photometric,
            ycbcr: Ycbcr {
                subsampling: sub,
                ..Ycbcr::DEFAULT
            },
            big_endian: false,
        };
        let raw_len = if photometric == 6 {
            let (uh, uv) = (u32::from(sub[0]), u32::from(sub[1]));
            (t.div_ceil(uh) * t.div_ceil(uv) * (uh * uv + 2)) as usize
        } else {
            (t * t) as usize * usize::from(spp) * usize::from(bits / 8)
        };
        let raw: Vec<u8> = (0..raw_len).map(|i| (i * 37 % 251) as u8).collect();
        for big_endian in [false, true] {
            if bits == 8 && big_endian {
                continue;
            }
            for compression in [1u16, 5, 8, 32946, 32773, 50000] {
                let data = compress(compression, &raw);
                for short in [false, true] {
                    // a stream that decodes short is padded
                    let data = if short {
                        data[..data.len() / 2].to_vec()
                    } else {
                        data.clone()
                    };
                    let tags = |wr: &mut W| {
                        let mut e = vec![
                            wr.short(259, compression),
                            wr.short(262, photometric),
                            wr.short(277, spp),
                            wr.shorts(258, &vec![bits; usize::from(spp)]),
                            wr.short(317, predictor),
                        ];
                        if photometric == 6 {
                            e.push(wr.shorts(530, &sub));
                        }
                        e
                    };
                    let codec = Codec::Samples(Arc::new(SampleSpec {
                        compression,
                        samples: Samples {
                            big_endian,
                            ..samples
                        },
                    }));
                    cases.push(tiff_case(
                        format!(
                            "samples {spp}x{bits} photometric {photometric} predictor {predictor} \
                             {sub:?} compression {compression} be {big_endian} short {short}"
                        ),
                        (t - 1, t - 3, t, t),
                        big_endian,
                        &tags,
                        &data,
                        codec,
                    ));
                }
            }
        }
    }
    cases
}

/// `raw` compressed as TIFF compression `c` stores it.
pub(super) fn compress(c: u16, raw: &[u8]) -> Vec<u8> {
    use std::io::Write;
    match c {
        1 => raw.to_vec(),
        5 => weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
            .encode(raw)
            .unwrap(),
        8 | 32946 => {
            let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(raw).unwrap();
            e.finish().unwrap()
        }
        // literal runs of at most 128 bytes
        32773 => raw
            .chunks(128)
            .flat_map(|c| std::iter::once((c.len() - 1) as u8).chain(c.iter().copied()))
            .collect(),
        50000 => zstd::bulk::compress(raw, 3).unwrap(),
        _ => unreachable!(),
    }
}

/// DICOM frames: RLE Lossless and uncompressed, as the test kit's instances hold them.
fn dicom_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for ts in [RLE, EXPLICIT] {
        let dcm = Dcm::new(ts);
        let bytes = dcm.bytes();
        let (tw, th) = dcm.tile;
        let cols = dcm.total.0.div_ceil(tw);
        for (f, data) in dcm.encoded_frames().into_iter().enumerate() {
            let f = f as u32;
            let codec = if ts == RLE {
                Codec::DicomRle(SampleLayout::RGB8)
            } else {
                Codec::Raw(RawLayout::Dicom {
                    components: 3,
                    allocated: 8,
                    stored: 8,
                    planar: false,
                })
            };
            cases.push(Case {
                name: format!("dicom {ts} frame {f}"),
                file: ("s.dcm", bytes.clone()),
                area: (f % cols * tw, f / cols * th, tw, th),
                codec,
                data,
                expect: Size { w: tw, h: th },
            });
        }
    }
    cases
}

/// CZI subblocks: JPEG XR (the fuzz seed), Zstandard v0 and v1 with and without HiLo packing,
/// uncompressed; BGR24 and BGR48.
fn czi_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let jxr: &[u8] = include_bytes!("../../../lamelle-testkit/data/seeds/jpegxr-czi-390x393");
    let side = |at: usize| 1 + u32::from(u16::from_le_bytes([jxr[at], jxr[at + 1]])) % 2048;
    let (jw, jh) = (side(1), side(3));
    let mut blocks = vec![(
        "jpegxr".to_string(),
        CziBlock {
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
        },
        Codec::JpegXr { wide: false },
    )];
    let (w, h) = (24u32, 10u32);
    for wide in [false, true] {
        let n = (w * h) as usize * if wide { 6 } else { 3 };
        let raw: Vec<u8> = (0..n).map(|i| (i * 13 % 256) as u8).collect();
        let pixel_type = if wide { 4 } else { 3 };
        let layout = RawLayout::Bgr { wide };
        let mut hilo = raw[0..n].iter().step_by(2).copied().collect::<Vec<u8>>();
        hilo.extend(raw.iter().skip(1).step_by(2));
        let z = |b: &[u8]| zstd::bulk::compress(b, 3).unwrap();
        let v1 = |flags: u8, b: &[u8]| {
            let mut v = vec![3, 1, flags];
            v.extend(z(b));
            v
        };
        for (name, compression, data, codec) in [
            ("raw", 0, raw.clone(), Codec::Raw(layout)),
            (
                "zstd0",
                5,
                z(&raw),
                Codec::Zstd {
                    czi_header: false,
                    layout,
                },
            ),
            (
                "zstd1",
                6,
                v1(0, &raw),
                Codec::Zstd {
                    czi_header: true,
                    layout,
                },
            ),
            (
                "zstd1 hilo",
                6,
                v1(1, &hilo),
                Codec::Zstd {
                    czi_header: true,
                    layout,
                },
            ),
        ] {
            blocks.push((
                format!("{name} wide {wide}"),
                CziBlock {
                    pixel_type,
                    compression,
                    x: 0,
                    y: 0,
                    w,
                    h,
                    ds: 1,
                    scene: None,
                    m: None,
                    data,
                },
                codec,
            ));
        }
    }
    for (name, b, codec) in blocks {
        let (bw, bh) = (b.w, b.h);
        let data = b.data.clone();
        cases.push(Case {
            name: format!("czi {name}"),
            file: ("s.czi", czi_bytes(&[b], &czi_xml(bw, bh, None), &[])),
            area: (0, 0, bw, bh),
            codec,
            data,
            expect: Size { w: bw, h: bh },
        });
    }
    cases
}

pub(super) fn all_cases() -> Vec<Case> {
    let mut cases = jpeg_cases();
    cases.extend(j2k_cases());
    cases.extend(sample_cases());
    cases.extend(dicom_cases());
    cases.extend(czi_cases());
    cases
}

/// The stored table of the codec streams.
pub(super) fn table_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lamelle-testkit/golden/codecs/pure-rust.json")
}

/// What this module makes of `case`, as a table value: the area's pixels, or a failure.
pub(super) fn table_value(o: &Outcome, case: &Case) -> String {
    let (_, _, w, h) = case.area;
    match o {
        Ok(px) => pixels(u64::from(w), u64::from(h), px),
        Err(_) => error(None),
    }
}

/// Every stream decoded against its recorded decode: the same pixels, or both failing. A table
/// recorded by another build (decoders, CPU level, architecture) is skipped with a message.
#[test]
fn the_codecs_decode_as_recorded() {
    let set = CodecSet::new();
    let build = Build::this();
    let t = Table::read(&table_path()).unwrap();
    if lamelle_testkit::golden::updating() {
        let got = all_cases()
            .iter()
            .map(|c| (c.name.clone(), table_value(&new_side(&set, c), c)))
            .collect::<Vec<_>>();
        t.updated(&build, |_| true, got)
            .write(&table_path())
            .unwrap();
        return;
    }
    if let Some(why) = t.other_build(&build) {
        println!("golden/codecs/pure-rust.json skipped: {why}");
        return;
    }
    let cases = all_cases();
    let got: std::collections::BTreeMap<String, String> = cases
        .iter()
        .map(|c| (c.name.clone(), table_value(&new_side(&set, c), c)))
        .collect();
    assert_eq!(got.len(), cases.len(), "two streams of one name");
    t.assert_matches(&got, "pure-rust");
    let decoded = got.values().filter(|v| !v.starts_with("error")).count();
    assert!(
        decoded * 10 >= cases.len() * 8,
        "{decoded} of {} decoded",
        cases.len()
    );
}
