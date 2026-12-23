//! What holds for every codec, on the streams of [`all_cases`], on restart segments, planes and
//! 12-bit versions of JPEG images and on 16-bit JPEG XR, sound and damaged.

use std::sync::Arc;

use bytes::Bytes;
use lamelle_testkit::restart::{grey_jpeg, one_component_jpeg};

use crate::core::{
    buf::BufPool,
    chunk::Chunk,
    error::{ChunkAt, Error},
    geom::{Rect, Size},
    limits::Limits,
    source::{Codec, DecodeCx, DecodeReq, Decoders, FrameRule, JpegColor, RestartJpeg},
    test_rng::Rng,
};

use super::{
    CodecSet,
    env::clip,
    jpeg,
    streams::{all_cases, records},
};

/// A stream, the codec that decodes it and the size its container gives it.
struct Stream {
    name: String,
    codec: Codec,
    data: Bytes,
    expect: Size,
}

/// One JPEG image as the restart segments of a level at 1/2^`shift`.
fn restart(name: &str, image: &[u8], shift: u8) -> Stream {
    let header = jpeg::parse_header(image).unwrap().unwrap();
    let expect = Size {
        w: header.width,
        h: header.height,
    };
    Stream {
        name: format!("restart {name} at 1/2^{shift}"),
        codec: Codec::RestartJpeg(Arc::new(RestartJpeg {
            header: Bytes::copy_from_slice(&image[..header.len]),
            sof: header.sof,
            segment: expect,
            ends_marked: false,
            shift,
        })),
        data: Bytes::copy_from_slice(&image[header.len..]),
        expect,
    }
}

fn streams() -> Vec<Stream> {
    let mut out: Vec<Stream> = all_cases()
        .into_iter()
        .map(|c| Stream {
            name: c.name,
            codec: c.codec,
            data: c.data.into(),
            expect: c.expect,
        })
        .collect();
    let kit = |b: &[u8]| records(b).swap_remove(0);
    for (name, image) in [
        (
            "4:4:4",
            kit(include_bytes!(
                "../../../lamelle-testkit/data/codec/jpeg444.bin"
            )),
        ),
        (
            "4:2:0",
            kit(include_bytes!(
                "../../../lamelle-testkit/data/codec/jpeg420.bin"
            )),
        ),
        // a grey of its own in each 8 x 8 square
        ("grey", grey_jpeg(72, 40, |x, y| (x * 29 + y * 53) as u8)),
    ] {
        out.extend((0..=3).map(|shift| restart(name, &image, shift)));
    }
    out.extend(deep_and_planes());
    let (w, h) = (56, 40);
    out.push(Stream {
        name: "JPEG XR of 16 bits".to_string(),
        codec: Codec::JpegXr { wide: true },
        data: Bytes::from_static(include_bytes!(
            "../../../lamelle-testkit/data/codec/rgb48-56x40.jxr"
        )),
        expect: Size { w, h },
    });
    out
}

/// JPEG streams of one and of three components, of 8 and of 12 bits a sample, as deep JPEG; and
/// those of 8 bits as the planes of a tile.
fn deep_and_planes() -> Vec<Stream> {
    let expect = Size { w: 72, h: 40 };
    let grey = |x: u32, y: u32| (x * 29 + y * 53) as u8;
    let mut out = Vec::new();
    for (components, image) in [
        (1, one_component_jpeg(expect.w, expect.h, grey)),
        (3, grey_jpeg(expect.w, expect.h, grey)),
    ] {
        let mut wide = image.clone();
        let sof = jpeg::parse_header(&image).unwrap().unwrap().sof;
        // an extended frame (SOF1) of 12 bits a sample
        wide[sof + 1] = 0xc1;
        wide[sof + 4] = 12;
        let frame = FrameRule::Exact;
        let color = JpegColor::Auto;
        let planes = Codec::Planes(Arc::new(Codec::Jpeg {
            tables: None,
            color,
            invert: false,
            frame,
            overwritten_absent: false,
        }));
        let deep = |stored| Codec::JpegDeep {
            color,
            stored,
            frame,
        };
        out.extend(
            [
                ("deep JPEG of 8 bits", deep(8), image.clone()),
                ("deep JPEG of 12 bits", deep(12), wide),
                ("JPEG planes", planes, image),
            ]
            .map(|(name, codec, data)| Stream {
                name: format!("{name}, {components} components"),
                codec,
                data: data.into(),
                expect,
            }),
        );
    }
    out
}

type Pixels = (u32, u32, Vec<u8>);

/// `data` decoded as `stream` is, at 1/2^`reduce`, all of it or `region`, with buffers of `bufs`.
/// The three planes of a tile are the same data.
fn decode(
    set: &CodecSet,
    bufs: &BufPool,
    stream: &Stream,
    data: &Bytes,
    reduce: u8,
    region: Option<Rect>,
) -> Result<Pixels, Error> {
    let limits = Limits::DEFAULT;
    let cx = DecodeCx {
        bufs,
        limits: &limits,
    };
    let req = DecodeReq {
        region,
        reduce,
        expect: stream.expect,
        at: ChunkAt {
            image: 0,
            level: 0,
            index: 0,
        },
    };
    let parts = match stream.codec {
        Codec::Planes(_) => vec![data.clone(); 3],
        _ => vec![data.clone()],
    };
    let chunk = set.decode(&stream.codec, &parts, &req, &cx)?;
    let Chunk::U8 { size, data, .. } = chunk else {
        panic!("{}: not an RGB8 chunk", stream.name);
    };
    Ok((size.w, size.h, data.into_vec()))
}

/// Regions of a `w` x `h` picture: all of it, single pixels, rows and columns, odd corners, over
/// each edge, past the picture, and eight at random.
fn regions(w: u32, h: u32, rng: &mut Rng) -> Vec<Rect> {
    let (wi, hi) = (i64::from(w), i64::from(h));
    let mut out = vec![
        Rect::new(0, 0, w, h),
        Rect::new(1, 1, 3, 5),
        Rect::new(wi - 1, hi - 1, 1, 1),
        Rect::new(wi / 2, 0, 1, h),
        Rect::new(0, hi / 2, w, 1),
        Rect::new(wi - 5, 3, 10, 4),
        Rect::new(5, hi - 3, 6, 9),
        Rect::new(-3, -2, 9, 7),
        Rect::new(wi, 0, 4, 4),
    ];
    out.extend((0..8).map(|_| window(w, h, rng)));
    out
}

/// A window that starts in a `w` x `h` picture and may pass its right and bottom edges.
fn window(w: u32, h: u32, rng: &mut Rng) -> Rect {
    let mut side = |n: u32| {
        let at = rng.below(u64::from(n)) as i64;
        (at, 1 + rng.below(u64::from(n)) as u32)
    };
    let ((x, w), (y, h)) = (side(w), side(h));
    Rect::new(x, y, w, h)
}

/// The pixels of `whole` that `region` covers.
fn cut((w, h, data): &Pixels, region: Rect) -> Pixels {
    let (x, y, cw, ch) = clip(region, *w, *h);
    let px = (y..y + ch)
        .flat_map(|row| {
            let at = (row * w + x) as usize * 3;
            &data[at..at + cw as usize * 3]
        })
        .copied()
        .collect();
    (cw, ch, px)
}

/// `data`, and `each` times: cut at a random place, and with one to three bytes changed.
fn damaged(data: &Bytes, each: usize, rng: &mut Rng) -> Vec<Bytes> {
    let mut out = vec![data.clone()];
    let len = data.len() as u64;
    for _ in 0..each {
        out.push(data.slice(..rng.below(len) as usize));
        let mut changed = data.to_vec();
        for _ in 0..=rng.below(3) {
            changed[rng.below(len) as usize] = rng.next_u64() as u8;
        }
        out.push(changed.into());
    }
    out
}

/// A part of a chunk is the whole decode cut to it, for every codec that decodes parts, at every
/// reduction it decodes.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri (many decodes)")]
fn a_part_is_the_whole_decode_cut() {
    let (set, bufs) = (CodecSet::new(), BufPool::new(0));
    let mut rng = Rng::new(1);
    let mut names = std::collections::BTreeSet::new();
    for s in streams() {
        let ability = s.codec.ability();
        if ability.regions.is_none() {
            continue;
        }
        names.insert(ability.name.to_string());
        for reduce in 0..=ability.reduce {
            let whole = decode(&set, &bufs, &s, &s.data, reduce, None).unwrap();
            for r in regions(whole.0, whole.1, &mut rng) {
                let part = decode(&set, &bufs, &s, &s.data, reduce, Some(r)).unwrap();
                assert!(part == cut(&whole, r), "{} 1/2^{reduce} {r:?}", s.name);
            }
        }
    }
    assert_eq!(names.len(), 3, "JPEG, JPEG 2000 and JPEG XR: {names:?}");
}

/// A damaged stream is refused, or decodes to no more than its codec says a chunk of its size
/// may hold; in both cases without a panic, whole, reduced and in part.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri (many decodes)")]
fn a_damaged_stream_stays_within_its_bound() {
    let (set, bufs) = (CodecSet::new(), BufPool::new(0));
    let mut rng = Rng::new(2);
    let (mut decoded, mut refused) = (0, 0);
    for s in streams() {
        let ability = s.codec.ability();
        let frame = ability.frame_pixels(s.expect, &Limits::DEFAULT);
        for (k, data) in damaged(&s.data, 8, &mut rng).iter().enumerate() {
            for reduce in [0, ability.reduce] {
                let most = ability.held_pixels(frame, reduce);
                let part = ability
                    .regions
                    .map(|_| window(s.expect.w, s.expect.h, &mut rng));
                for region in std::iter::once(None).chain(part.map(Some)) {
                    match decode(&set, &bufs, &s, data, reduce, region) {
                        Err(_) => refused += 1,
                        Ok((w, h, px)) => {
                            decoded += 1;
                            let pixels = u64::from(w) * u64::from(h);
                            assert!(
                                pixels <= most && px.len() as u64 == pixels * 3,
                                "{} variant {k} 1/2^{reduce} {region:?}: {w}x{h}, at most {most}",
                                s.name
                            );
                        }
                    }
                }
            }
        }
    }
    assert!(decoded > 1000 && refused > 1000, "{decoded}, {refused}");
}

/// A decode that succeeds, whole, reduced or in part, writes every pixel it returns: whatever its
/// buffer held before, the answer is the same.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri (many decodes)")]
fn no_pixel_is_left_from_the_buffer() {
    let set = CodecSet::new();
    let mut rng = Rng::new(3);
    let mut decoded = 0;
    for s in streams() {
        // some samples of the table are cut short on purpose; these streams are all sound
        if let Codec::JpegDeep { .. } | Codec::Planes(_) | Codec::JpegXr { .. } = s.codec {
            let sound = decode(&set, &BufPool::new(0), &s, &s.data, 0, None);
            assert!(sound.is_ok(), "{}: {:?}", s.name, sound.err());
        }
        let ability = s.codec.ability();
        let part = ability
            .regions
            .map(|_| window(s.expect.w, s.expect.h, &mut rng));
        for (k, data) in damaged(&s.data, 8, &mut rng).iter().enumerate() {
            for region in std::iter::once(None).chain(part.map(Some)) {
                for reduce in [0, ability.reduce] {
                    let [clear, dirty] = [0, 0xaa].map(|byte| {
                        decode(&set, &BufPool::holding(byte), &s, data, reduce, region).ok()
                    });
                    decoded += usize::from(clear.is_some());
                    assert!(
                        clear == dirty,
                        "{} variant {k} 1/2^{reduce} {region:?}",
                        s.name
                    );
                }
            }
        }
    }
    assert!(decoded > 1000, "{decoded} decoded");
}
