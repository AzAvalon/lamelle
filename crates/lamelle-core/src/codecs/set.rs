//! The codec set: the decoder of each codec and the decode of every chunk.

use std::borrow::Cow;

use bytes::Bytes;

use crate::core::{
    chunk::Chunk,
    error::{CodecName, CorruptKind, Error, InvalidRequest, Result, corrupt, decode_err},
    geom::Size,
    log,
    pixel::SampleLayout,
    simd::planes8_to_rgb8,
    source::{Codec, DecodeCx, DecodeReq, Decoders, FrameInfo, FrameRule, J2kColor, SampleSpec},
};

use super::{
    bmp::decode_bmp,
    check::check_size,
    env::{Env, Grey, Tile},
    fields::{le_i32, le_u16, le_u32},
    j2k, jpeg, jpegxr, packed,
    png::decode_png,
    raw::{decode_raw, decode_zstd},
    rle::rle,
    samples::decode_tiff_samples,
    sniff,
    webp::{self, decode_webp},
    ycbcr::Tables,
};

/// Decodes chunks: one decoder a codec, and the YCbCr tables every decode shares. The core
/// holds it as `Arc<dyn Decoders>`.
pub(crate) struct CodecSet {
    tables: Box<Tables>,
}

impl CodecSet {
    pub(crate) fn new() -> CodecSet {
        CodecSet {
            tables: Box::new(Tables::new()),
        }
    }

    fn env<'a>(&'a self, cx: &DecodeCx<'a>) -> Env<'a> {
        Env {
            tables: &self.tables,
            bufs: cx.bufs,
            limits: cx.limits,
        }
    }

    fn decode_tile(
        &self,
        codec: &Codec,
        data: &[u8],
        parts: &[Bytes],
        req: &DecodeReq,
        env: Env<'_>,
    ) -> Result<Tile> {
        let shift = u32::from(req.reduce);
        let expect = (req.expect.w, req.expect.h);
        let (w, h) = expect;
        let name = self.name(codec);
        let t = match codec {
            Codec::Jpeg {
                tables,
                color,
                invert,
                frame,
                ..
            } => {
                let declared = Some(declared(*frame, expect));
                let tables = tables.as_deref();
                // with a region, the whole frame's size is checked and the part returned
                let (mut t, whole) =
                    jpeg::decode(env, data, tables, *color, shift, declared, req.region)?;
                if *invert {
                    // white is zero
                    t.data.iter_mut().for_each(|v| *v = 255 - *v);
                }
                fits(*frame, whole, req, name)?;
                t
            }
            Codec::JpegDeep {
                color,
                stored,
                frame,
            } => {
                let declared = Some(declared(*frame, expect));
                let t = jpeg::decode_deep(env, data, *color, u32::from(*stored), declared)?;
                fits(*frame, (t.width, t.height), req, name)?;
                t
            }
            Codec::RestartJpeg(rj) => {
                // the level's own scale; `expect` is the frame before it
                if rj.shift > 3 {
                    return Err(decode_err(
                        name,
                        format!("JPEG: restart blocks at 1/2^{}", rj.shift),
                    ));
                }
                let at = DecodeReq {
                    region: None,
                    reduce: rj.shift,
                    expect: req.expect,
                    at: req.at,
                };
                let denom = 1 << rj.shift;
                // the whole frame's size is checked, the part returned
                let (t, whole) =
                    jpeg::decode_block(env, rj, parts, expect, denom, rj.ends_marked, req.region)?;
                fits(FrameRule::Exact, whole, &at, name)?;
                t
            }
            Codec::J2k { color, frame } => {
                let ycbcr = match color {
                    J2kColor::Rgb => false,
                    J2kColor::YCbCr => true,
                    // YBR_ICT and YBR_RCT normally mean the codestream holds the transform;
                    // some writers store YCbCr samples without it (OpenSlide then shows them
                    // unconverted)
                    J2kColor::YCbCrUnlessTransformed => j2k::codestream_mct(data) == Some(false),
                };
                let declared = Some(declared(*frame, expect));
                // the whole picture's size is checked, the part returned
                let (t, whole) = j2k::decode(env, data, ycbcr, shift, declared, req.region)?;
                fits(*frame, whole, req, name)?;
                t
            }
            Codec::JpegXr { wide } => jpegxr::decode_rgb(env, data, w, h, *wide, req.region)?,
            Codec::Samples(spec) => {
                let SampleSpec {
                    compression,
                    samples,
                } = **spec;
                decode_tiff_samples(env, compression, data, w, h, samples)?
            }
            Codec::DicomRle(layout) => {
                if *layout != SampleLayout::RGB8 {
                    return Err(decode_err(
                        CodecName::Rle,
                        "unsupported: RLE of other than RGB8",
                    ));
                }
                rle(env, data, w, h)?
            }
            Codec::Zstd { czi_header, layout } => {
                decode_zstd(env, *czi_header, *layout, data, w, h)?
            }
            Codec::Png => decode_png(env, data, w, h, None)?,
            Codec::Bmp => decode_bmp(env, data, w, h)?,
            Codec::Raw(layout) => decode_raw(env, *layout, data, w, h)?,
            Codec::Sniff { raw } => sniff::decode(env, data, expect, *raw)?,
            Codec::Custom(_) => unreachable!("decoded by its own decoder"),
            Codec::Planes(inner) => self.decode_planes(inner, parts, req, env)?,
            Codec::Items(_) => unreachable!("decoded as its inner codec"),
            Codec::Webp => decode_webp(env, data, w, h)?,
            Codec::Packed(packed) => {
                if data.is_empty() {
                    check_size(name, u64::from(w), u64::from(h), env.limits)?;
                    // within `decode_pixels`
                    let n = w as usize * h as usize * 3;
                    Tile::new(w, h, env.bufs.filled(n, &[packed.fill; 3]))
                } else if packed.plain_samples() == Some(3) {
                    Tile::new(w, h, packed::samples(env, packed, data, expect, 3)?)
                } else {
                    let stream = packed::stream(env, packed, data, expect)?;
                    match &packed.inner {
                        Codec::Png => decode_png(env, &stream, w, h, Some(packed.colors))?,
                        inner => {
                            if matches!(inner, Codec::Jpeg { .. }) {
                                packed::check_jpeg(packed, &stream)?;
                            }
                            self.decode_tile(inner, &stream, &[], req, env)?
                        }
                    }
                }
            }
        };
        Ok(t)
    }

    /// Red, green and blue stored apart ([`Codec::Planes`]): each part decoded by `inner` as grey
    /// samples, then interleaved.
    fn decode_planes(
        &self,
        inner: &Codec,
        parts: &[Bytes],
        req: &DecodeReq,
        env: Env<'_>,
    ) -> Result<Tile> {
        let name = self.name(inner);
        let [r, g, b] = parts else {
            return Err(decode_err(
                name,
                format!("a tile of {} of 3 planes", parts.len()),
            ));
        };
        check_size(
            name,
            u64::from(req.expect.w),
            u64::from(req.expect.h),
            env.limits,
        )?;
        let r = self.decode_plane(inner, r, req, env)?;
        let g = self.decode_plane(inner, g, req, env)?;
        let b = self.decode_plane(inner, b, req, env)?;
        // within `decode_pixels` (above)
        let (w, h) = (req.expect.w as usize, req.expect.h as usize);
        let mut data = env.bufs.for_overwrite::<u8>(w * h * 3);
        for y in 0..h {
            planes8_to_rgb8(
                &r.data[y * r.width as usize..][..w],
                &g.data[y * g.width as usize..][..w],
                &b.data[y * b.width as usize..][..w],
                &mut data[y * w * 3..][..w * 3],
            );
        }
        Ok(Tile::new(req.expect.w, req.expect.h, data))
    }

    /// One plane of a tile, at least as large as the tile. A JPEG stream of one component is
    /// decoded as its samples; anything else as RGB, of which a grey image holds each sample
    /// three times: the first is kept.
    fn decode_plane(
        &self,
        inner: &Codec,
        data: &Bytes,
        req: &DecodeReq,
        env: Env<'_>,
    ) -> Result<Grey> {
        let mut plane = None;
        if let Codec::Jpeg {
            tables,
            invert,
            frame,
            ..
        } = inner
        {
            let declared = Some(declared(*frame, (req.expect.w, req.expect.h)));
            plane = jpeg::decode_grey(env, data, tables.as_deref(), declared)?;
            if let Some(plane) = plane.as_mut().filter(|_| *invert) {
                plane.data.iter_mut().for_each(|v| *v = 255 - *v);
            }
        }
        if let Codec::Packed(packed) = inner
            && packed.plain_samples() == Some(1)
            && !data.is_empty()
        {
            let size = (req.expect.w, req.expect.h);
            plane = Some(Grey {
                width: size.0,
                height: size.1,
                data: packed::samples(env, packed, data, size, 1)?,
            });
        }
        let plane = match plane {
            Some(plane) => plane,
            None => {
                let t = self.decode_tile(inner, data, std::slice::from_ref(data), req, env)?;
                let mut samples = env.bufs.empty::<u8>(t.data.len() / 3);
                samples.extend(t.data.as_chunks::<3>().0.iter().map(|p| p[0]));
                Grey {
                    width: t.width,
                    height: t.height,
                    data: samples,
                }
            }
        };
        if plane.width < req.expect.w || plane.height < req.expect.h {
            return Err(decode_err(
                self.name(inner),
                format!("a plane smaller than {}x{}", req.expect.w, req.expect.h),
            ));
        }
        Ok(plane)
    }
}

/// True when a JPEG stream starts where its marker should be with `11` or `ff 11`: an Aperio
/// scanner overwrote the start of the tile (checked on the tile's own bytes).
pub(crate) fn overwritten(stream: &[u8]) -> bool {
    matches!(stream, [0x11, _, ..] | [0xff, 0x11, ..])
}

/// The frame a stream may declare at most under `rule`.
fn declared(rule: FrameRule, expect: (u32, u32)) -> (u32, u32) {
    match rule {
        FrameRule::Exact | FrameRule::AtMost => expect,
        FrameRule::Within(max) => (max.w, max.h),
    }
}

/// The decoded size against the request, as the format requires: at least the
/// expected size (rounded down at a reduced decode), or for [`FrameRule::AtMost`] (VSI) not
/// empty. A frame larger than allowed was refused before decoding.
fn fits(rule: FrameRule, (tw, th): (u32, u32), req: &DecodeReq, codec: CodecName) -> Result<()> {
    let d = 1u32 << req.reduce.min(3);
    let (w, h) = (req.expect.w / d, req.expect.h / d);
    let short = match rule {
        FrameRule::Exact | FrameRule::Within(_) => tw < w || th < h,
        // not reached today, kept as the rule: the codecs that take a frame rule (`Jpeg`,
        // `JpegDeep`, `J2k`) refuse an empty frame in their decoders first (tests
        // `empty_frames_are_errors` in jpeg/decode.rs, `images_of_no_pixel_are_refused` in
        // j2k/codestream.rs), and VSI's `Sniff` does not come here: sniff.rs refuses its empty
        // tiles itself
        FrameRule::AtMost => tw == 0 || th == 0,
    };
    if short {
        return Err(decode_err(
            codec,
            format!("frame {tw}x{th} at 1/{d} smaller than {w}x{h}"),
        ));
    }
    Ok(())
}

/// The values of the DICOM items of a chunk, joined ([`Codec::Items`]): each item an 8-byte
/// header (tag, then a little-endian length) and that many bytes, the last one cut at the end
/// of the chunk. One item filling the chunk is the usual case and copies nothing. What
/// follows the last whole header is not a value.
fn item_values(parts: &[Bytes]) -> Result<Bytes> {
    let raw = match parts {
        [one] => one.clone(),
        _ => Bytes::from(joined(parts)?.into_owned()),
    };
    let item_len = |p: usize| {
        p.checked_add(4)
            .and_then(|at| le_u32(&raw, at))
            .and_then(|l| usize::try_from(l).ok())
    };
    if item_len(0).is_some_and(|l| l.checked_add(8) == Some(raw.len())) {
        return Ok(raw.slice(8..));
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut p = 0usize;
    // a length was read at p + 4: the header ends within the chunk
    while let Some(l) = item_len(p) {
        let start = p + 8;
        let end = start.saturating_add(l);
        out.extend_from_slice(&raw[start..end.min(raw.len())]);
        p = end;
    }
    Ok(out.into())
}

/// The bytes of a chunk stored in several ranges, joined; one range as it is.
fn joined(parts: &[Bytes]) -> Result<Cow<'_, [u8]>> {
    match parts {
        [one] => Ok(Cow::Borrowed(one)),
        [] => Err(decode_err(CodecName::Raw, "a chunk of no range")),
        _ => {
            let n = parts
                .iter()
                .try_fold(0usize, |n, p| n.checked_add(p.len()))
                .ok_or_else(|| decode_err(CodecName::Raw, "a chunk past the address space"))?;
            let mut v = Vec::with_capacity(n);
            for p in parts {
                v.extend_from_slice(p);
            }
            Ok(Cow::Owned(v))
        }
    }
}

/// The error with the chunk it comes from, when it is a decode error that does not say.
fn located(e: Error, req: &DecodeReq) -> Error {
    match e {
        Error::Decode {
            codec,
            at: None,
            source,
        } => Error::Decode {
            codec,
            at: Some(req.at),
            source,
        },
        e => e,
    }
}

fn info(w: u64, h: u64, codec: CodecName) -> Result<FrameInfo> {
    let (Ok(w), Ok(h)) = (u32::try_from(w), u32::try_from(h)) else {
        return Err(decode_err(codec, format!("a frame of {w}x{h} pixels")));
    };
    Ok(FrameInfo {
        size: Size { w, h },
        layout: SampleLayout::RGB8,
    })
}

impl Decoders for CodecSet {
    fn probe(&self, codec: &Codec, parts: &[Bytes]) -> Result<FrameInfo> {
        if let Codec::Custom(d) = codec {
            return d.probe(parts);
        }
        // the first plane: the three are the same size
        if let Codec::Planes(inner) = codec {
            return self.probe(inner, parts.get(..1).unwrap_or_default());
        }
        if let Codec::Items(inner) = codec {
            return self.probe(inner, &[item_values(parts)?]);
        }
        let name = self.name(codec);
        let data = joined(parts)?;
        let data = &data[..];
        let jpeg = |s: &[u8]| {
            let h = jpeg::parse_header(s)?
                .ok_or_else(|| decode_err(CodecName::Jpeg, "JPEG: no scan"))?;
            info(u64::from(h.width), u64::from(h.height), CodecName::Jpeg)
        };
        let j2k = |s: &[u8]| {
            let (w, h) =
                j2k::size(s).ok_or_else(|| decode_err(CodecName::J2k, "JPEG 2000: no SIZ"))?;
            info(w, h, CodecName::J2k)
        };
        match codec {
            Codec::Jpeg { .. } | Codec::JpegDeep { .. } => jpeg(data),
            Codec::RestartJpeg(rj) => jpeg(&rj.header),
            Codec::J2k { .. } => j2k(data),
            Codec::Sniff { .. } if sniff::is_j2k(data) => j2k(data),
            Codec::Sniff { .. } if data.starts_with(&[0xff, 0xd8, 0xff]) => jpeg(data),
            Codec::JpegXr { .. } => {
                let i =
                    lamelle_jxr::read_header(data).map_err(|e| decode_err(CodecName::JpegXr, e))?;
                info(u64::from(i.width), u64::from(i.height), CodecName::JpegXr)
            }
            Codec::Png => {
                let mut dec = png::Decoder::new(std::io::Cursor::new(data));
                dec.set_transformations(
                    png::Transformations::EXPAND | png::Transformations::STRIP_16,
                );
                let r = dec.read_info().map_err(|e| decode_err(CodecName::Png, e))?;
                let i = r.info();
                info(u64::from(i.width), u64::from(i.height), CodecName::Png)
            }
            Codec::Bmp => {
                let (Some(w), Some(h), Some(_)) =
                    (le_i32(data, 18), le_i32(data, 22), le_u16(data, 28))
                else {
                    return Err(decode_err(CodecName::Bmp, "no header"));
                };
                if !data.starts_with(b"BM") || w < 0 {
                    return Err(decode_err(CodecName::Bmp, "no header"));
                }
                info(
                    w.unsigned_abs().into(),
                    h.unsigned_abs().into(),
                    CodecName::Bmp,
                )
            }
            Codec::Webp => {
                let (w, h) = webp::size(data)?;
                info(w.into(), h.into(), CodecName::Webp)
            }
            Codec::Packed(packed) if packed.steps.is_empty() => self.probe(&packed.inner, parts),
            _ => Err(decode_err(
                name,
                "no frame header: the container gives the size",
            )),
        }
    }

    fn decode(
        &self,
        codec: &Codec,
        parts: &[Bytes],
        req: &DecodeReq,
        cx: &DecodeCx<'_>,
    ) -> Result<Chunk> {
        if let Codec::Custom(d) = codec {
            return d.decode(parts, req, cx).and_then(Chunk::checked);
        }
        if let Codec::Items(inner) = codec {
            return self.decode(inner, &[item_values(parts)?], req, cx);
        }
        if let Codec::Jpeg {
            overwritten_absent: true,
            ..
        } = codec
            && parts.first().is_some_and(|p| overwritten(p))
        {
            log::debug!(
                "JPEG tile with an overwritten marker ({}): drawn from the finer level",
                req.at
            );
            return Ok(Chunk::Absent);
        }
        if req.region.is_some() && !self.decodes_regions(codec) {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                format!("a part of a {} chunk asked for", self.name(codec)),
            ));
        }
        if !self.can_reduce(codec, req.reduce) {
            return Err(Error::InvalidRequest(InvalidRequest::Reduce {
                shift: req.reduce,
            }));
        }
        let env = self.env(cx);
        let t = match codec {
            // the segments are joined behind the header by the decoder itself
            Codec::RestartJpeg(_) | Codec::Planes(_) => {
                self.decode_tile(codec, &[], parts, req, env)
            }
            _ => joined(parts).and_then(|data| self.decode_tile(codec, &data, parts, req, env)),
        };
        t.and_then(Tile::into_chunk).map_err(|e| located(e, req))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::core::{
        buf::BufPool,
        error::{ChunkAt, ErrorKind},
        geom::Rect,
        limits::Limits,
        source::{JpegColor, RawLayout},
    };

    /// The first tile of the test kit's 64 x 64 JPEG tiles of 4:4:4.
    fn jpeg444() -> Bytes {
        let b = include_bytes!("../../../lamelle-testkit/data/codec/jpeg444.bin");
        let len = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
        Bytes::copy_from_slice(&b[4..4 + len])
    }

    fn jpeg(frame: FrameRule) -> Codec {
        Codec::Jpeg {
            tables: None,
            color: JpegColor::Auto,
            invert: false,
            frame,
            overwritten_absent: false,
        }
    }

    fn req(w: u32, h: u32, reduce: u8) -> DecodeReq {
        DecodeReq {
            region: None,
            reduce,
            expect: Size { w, h },
            at: ChunkAt {
                image: 0,
                level: 2,
                index: 7,
            },
        }
    }

    fn decode(codec: &Codec, parts: &[Bytes], req: &DecodeReq) -> Result<Chunk> {
        let set = CodecSet::new();
        let (bufs, limits) = (BufPool::new(0), Limits::DEFAULT);
        set.decode(
            codec,
            parts,
            req,
            &DecodeCx {
                bufs: &bufs,
                limits: &limits,
            },
        )
    }

    fn size(c: &Chunk) -> (u32, u32) {
        let s = c.size().unwrap();
        (s.w, s.h)
    }

    /// The tolerance of each format: exactly the expected frame (DICOM, MIRAX), a frame up
    /// to the nominal tile decoding to at least the expected size (TIFF), any non-empty frame
    /// up to the expected one (VSI). A frame past the bound is refused before decoding.
    #[rstest::rstest]
    #[case::exact(FrameRule::Exact, (64, 64), Ok((64, 64)))]
    #[case::exact_larger_frame(FrameRule::Exact, (63, 64), Err(ErrorKind::BadInput))]
    #[case::exact_smaller_frame(FrameRule::Exact, (65, 64), Err(ErrorKind::BadInput))]
    #[case::within_bottom_strip_stored_whole(FrameRule::Within(Size { w: 64, h: 64 }), (64, 40), Ok((64, 64)))]
    #[case::within_past_the_tile(FrameRule::Within(Size { w: 64, h: 32 }), (64, 32), Err(ErrorKind::BadInput))]
    #[case::within_short(FrameRule::Within(Size { w: 128, h: 128 }), (128, 128), Err(ErrorKind::BadInput))]
    #[case::at_most(FrameRule::AtMost, (100, 100), Ok((64, 64)))]
    #[case::at_most_larger_frame(FrameRule::AtMost, (64, 63), Err(ErrorKind::BadInput))]
    fn frames_fit_as_recorded(
        #[case] frame: FrameRule,
        #[case] expect: (u32, u32),
        #[case] want: std::result::Result<(u32, u32), ErrorKind>,
    ) {
        let got = decode(&jpeg(frame), &[jpeg444()], &req(expect.0, expect.1, 0));
        assert_eq!(got.as_ref().map(size).map_err(Error::kind), want);
    }

    /// At 1/2^shift the decoded size is checked against the expected one rounded down.
    #[test]
    fn reduced_frames_fit_rounded_down() {
        let c = decode(&jpeg(FrameRule::Exact), &[jpeg444()], &req(64, 64, 2)).unwrap();
        assert_eq!(size(&c), (16, 16));
        let e = decode(
            &jpeg(FrameRule::Within(Size { w: 64, h: 64 })),
            &[jpeg444()],
            &req(64, 63, 3),
        );
        assert_eq!(size(&e.unwrap()), (8, 8));
    }

    /// A reduction the codec does not decode is refused before decoding, as a caller's error:
    /// any of a codec that decodes whole, past 1/8 of the others.
    #[test]
    fn reductions_a_codec_does_not_decode_are_refused() {
        let raw = Codec::Raw(RawLayout::Bgr { wide: false });
        let e = decode(&raw, &[Bytes::from(vec![0u8; 12])], &req(2, 2, 1))
            .err()
            .unwrap();
        assert!(
            matches!(
                e,
                Error::InvalidRequest(InvalidRequest::Reduce { shift: 1 })
            ),
            "{e}"
        );
        let e = decode(&jpeg(FrameRule::Exact), &[jpeg444()], &req(64, 64, 4))
            .err()
            .unwrap();
        assert_eq!(e.kind(), ErrorKind::Caller);
    }

    /// A JPEG tile cut short decodes in part above the damage, to the pixels of the sound tile,
    /// while the tile whole, or a part that reaches the damage, is an error.
    #[test]
    fn a_part_does_not_see_the_damage_below_it() {
        let sound = jpeg444();
        let cut = [sound.slice(..sound.len() * 3 / 4)];
        let codec = jpeg(FrameRule::Exact);
        let part = |parts: &[Bytes], h| {
            let mut r = req(64, 64, 0);
            r.region = Some(Rect::new(8, 0, 16, h));
            decode(&codec, parts, &r)
        };
        assert!(decode(&codec, &cut, &req(64, 64, 0)).is_err());
        assert!(part(&cut, 64).is_err());
        let (Chunk::U8 { data: got, .. }, Chunk::U8 { data: want, .. }) =
            (part(&cut, 16).unwrap(), part(&[sound], 16).unwrap())
        else {
            panic!("RGB8 chunks");
        };
        assert_eq!(got[..], want[..]);
    }

    /// A chunk stored in several ranges decodes as their bytes joined; none is an error.
    /// DICOM items: one filling the chunk, several, a last one cut at the chunk's end, a header
    /// cut short, a length near `u32::MAX`; decoded and probed as their inner codec.
    #[test]
    fn dicom_items_are_their_values_joined() {
        let item = |v: &[u8]| {
            let mut b = vec![0xfe, 0xff, 0x00, 0xe0];
            b.extend_from_slice(&u32::try_from(v.len()).unwrap().to_le_bytes());
            b.extend_from_slice(v);
            b
        };
        let values = |b: Vec<u8>| item_values(&[Bytes::from(b)]).unwrap().to_vec();
        assert_eq!(values(item(b"abcd")), b"abcd");
        assert_eq!(values([item(b"ab"), item(b"cde")].concat()), b"abcde");
        assert_eq!(
            values([item(b"ab"), item(b"cdef")[..10].to_vec()].concat()),
            b"abcd"
        );
        assert_eq!(
            values([item(b"ab"), vec![0xfe, 0xff, 0, 0xe0, 9]].concat()),
            b"ab"
        );
        let mut huge = item(b"ab");
        huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            values([huge, item(b"cd")].concat()),
            [b"ab".as_slice(), &item(b"cd")].concat()
        );
        assert_eq!(values(Vec::new()), b"");
        // split over two ranges
        let two = [
            Bytes::from(item(b"ab")[..5].to_vec()),
            Bytes::from(item(b"ab")[5..].to_vec()),
        ];
        assert_eq!(&item_values(&two).unwrap()[..], b"ab");

        let j = jpeg444();
        let inner = jpeg(FrameRule::Exact);
        let items = Codec::Items(Arc::new(inner.clone()));
        let wrapped = Bytes::from([item(&j[..100]), item(&j[100..])].concat());
        let Chunk::U8 { data: want, .. } =
            decode(&inner, std::slice::from_ref(&j), &req(64, 64, 0)).unwrap()
        else {
            panic!("RGB8 chunk");
        };
        let Chunk::U8 { data: got, .. } =
            decode(&items, std::slice::from_ref(&wrapped), &req(64, 64, 0)).unwrap()
        else {
            panic!("RGB8 chunk");
        };
        assert_eq!(got[..], want[..]);
        let set = CodecSet::new();
        assert_eq!(
            set.probe(&items, std::slice::from_ref(&wrapped))
                .unwrap()
                .size,
            Size { w: 64, h: 64 }
        );
    }

    #[test]
    fn ranges_are_joined() {
        let j = jpeg444();
        let whole = decode(
            &jpeg(FrameRule::Exact),
            std::slice::from_ref(&j),
            &req(64, 64, 0),
        )
        .unwrap();
        let parts = [j.slice(..100), j.slice(100..101), j.slice(101..)];
        let split = decode(&jpeg(FrameRule::Exact), &parts, &req(64, 64, 0)).unwrap();
        let (Chunk::U8 { data: a, .. }, Chunk::U8 { data: b, .. }) = (whole, split) else {
            panic!("RGB8 chunks");
        };
        assert_eq!(a[..], b[..]);
        assert!(decode(&jpeg(FrameRule::Exact), &[], &req(64, 64, 0)).is_err());
    }

    /// Separate planes: three grey parts of the inner codec, the first sample of each pixel
    /// interleaved into RGB. Another count of parts is an error, a reduced decode is refused,
    /// the probe is the first plane's.
    #[test]
    fn separate_planes_are_interleaved() {
        use crate::core::source::{Samples, Ycbcr};
        let grey = Codec::Samples(Arc::new(SampleSpec {
            compression: 1,
            samples: Samples {
                per_pixel: 1,
                bits: 8,
                predictor: 1,
                photometric: 1,
                ycbcr: Ycbcr::DEFAULT,
                big_endian: false,
            },
        }));
        let planes = Codec::Planes(Arc::new(grey));
        let part = |k: u8| Bytes::from((0..6u8).map(|i| i * 10 + k).collect::<Vec<_>>());
        let rgb = [part(1), part(2), part(3)];
        let Chunk::U8 { size, data, .. } = decode(&planes, &rgb, &req(3, 2, 0)).unwrap() else {
            panic!("an RGB8 chunk");
        };
        assert_eq!((size.w, size.h), (3, 2));
        let want: Vec<u8> = (0..6u8)
            .flat_map(|i| [i * 10 + 1, i * 10 + 2, i * 10 + 3])
            .collect();
        assert_eq!(data[..], want[..]);
        for n in [0, 1, 2, 4] {
            let parts: Vec<Bytes> = (1..=n).map(part).collect();
            let e = decode(&planes, &parts, &req(3, 2, 0)).err().unwrap();
            assert!(e.to_string().contains("of 3 planes"), "{n}: {e}");
        }
        let e = decode(&planes, &rgb, &req(2, 2, 1)).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Caller);

        // JPEG planes: three copies of one colour tile give its first sample three times
        let planes = Codec::Planes(Arc::new(jpeg(FrameRule::Within(Size { w: 64, h: 64 }))));
        let j = jpeg444();
        let Chunk::U8 { data: three, .. } =
            decode(&planes, &[j.clone(), j.clone(), j.clone()], &req(64, 64, 0)).unwrap()
        else {
            panic!("an RGB8 chunk");
        };
        let Chunk::U8 { data: one, .. } = decode(
            &jpeg(FrameRule::Exact),
            std::slice::from_ref(&j),
            &req(64, 64, 0),
        )
        .unwrap() else {
            panic!("an RGB8 chunk");
        };
        let want: Vec<u8> = one.chunks(3).flat_map(|p| [p[0]; 3]).collect();
        assert_eq!(three[..], want[..]);
        let set = CodecSet::new();
        let info = set.probe(&planes, &[j.clone(), j.clone(), j]).unwrap();
        assert_eq!((info.size.w, info.size.h), (64, 64));
    }

    /// Each colour of a tile of JPEG planes is the first sample its plane has when decoded alone:
    /// for planes of one component larger than the tile, inverted or not, and beside a plane of
    /// three components.
    /// A plane smaller than the tile is refused.
    #[rstest::rstest]
    fn jpeg_planes_hold_the_samples_of_their_streams(
        #[values(false, true)] invert: bool,
        #[values(false, true)] with_colour: bool,
    ) {
        use lamelle_testkit::restart::one_component_jpeg;

        let codec = Codec::Jpeg {
            tables: None,
            color: JpegColor::Auto,
            invert,
            frame: FrameRule::Within(Size { w: 72, h: 80 }),
            overwritten_absent: false,
        };
        let grey =
            |w, h, k: u32| Bytes::from(one_component_jpeg(w, h, |x, y| (x * 9 + y * 5 + k) as u8));
        let last = if with_colour {
            jpeg444()
        } else {
            grey(64, 64, 90)
        };
        let planes = [grey(72, 61, 1), grey(65, 80, 40), last];
        let (w, h) = (63, 61);
        let of_tile = |c: Chunk| {
            let Chunk::U8 { size, data, .. } = c else {
                panic!("an RGB8 chunk");
            };
            let row = size.w as usize * 3;
            let rows = data.chunks_exact(row).take(h as usize);
            rows.flat_map(|r| r[..w as usize * 3].to_vec())
                .collect::<Vec<u8>>()
        };
        let tile = Codec::Planes(Arc::new(codec.clone()));
        let got = of_tile(decode(&tile, &planes, &req(w, h, 0)).unwrap());
        assert_eq!(got.len(), w as usize * h as usize * 3);
        for (k, plane) in planes.iter().enumerate() {
            let alone = decode(&codec, std::slice::from_ref(plane), &req(w, h, 0)).unwrap();
            let alone = of_tile(alone);
            assert!(
                got.iter().skip(k).step_by(3).eq(alone.iter().step_by(3)),
                "plane {k}"
            );
        }
        let e = decode(&tile, &planes, &req(66, 61, 0)).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
    }

    /// A decode error names the chunk it comes from.
    #[test]
    fn decode_errors_name_their_chunk() {
        let e = decode(
            &jpeg(FrameRule::Exact),
            &[Bytes::from_static(&[1, 2, 3])],
            &req(8, 8, 0),
        );
        let Err(Error::Decode { at, codec, .. }) = e else {
            panic!("{e:?}", e = e.map(|c| size(&c)));
        };
        assert_eq!((at.map(|a| a.index), codec), (Some(7), CodecName::Jpeg));
    }

    /// The frame a header declares, without decoding; codecs whose size the container gives
    /// have none.
    #[test]
    fn probes_read_headers() {
        let set = CodecSet::new();
        let info = set.probe(&jpeg(FrameRule::Exact), &[jpeg444()]).unwrap();
        assert_eq!(
            (info.size.w, info.size.h, info.layout),
            (64, 64, SampleLayout::RGB8)
        );
        let cs = &include_bytes!("../../fuzz/seeds/j2k/codestream-rgb")[1..];
        let j2k = Codec::J2k {
            color: J2kColor::Rgb,
            frame: FrameRule::Exact,
        };
        let info = set.probe(&j2k, &[Bytes::from_static(cs)]).unwrap();
        assert_eq!((info.size.w, info.size.h), (32, 24));
        let sniff = Codec::Sniff { raw: true };
        assert_eq!(
            set.probe(&sniff, &[Bytes::from_static(cs)]).unwrap().size.w,
            32
        );
        assert!(set.probe(&sniff, &[Bytes::from_static(&[0; 16])]).is_err());
        let raw = Codec::Raw(RawLayout::Bgr { wide: false });
        assert!(set.probe(&raw, &[Bytes::from_static(&[0; 16])]).is_err());
        assert!(
            set.probe(&Codec::Bmp, &[Bytes::from_static(b"BM")])
                .is_err()
        );
    }

    /// A block of one restart segment that does not end with a marker: VMS (`ends_marked`)
    /// refuses it, NDPI decodes it as it is, to the pixels of the whole stream. The segment
    /// is the test kit's 64 x 64 tile behind its header, without its EOI.
    #[test]
    fn one_segment_blocks_end_with_a_marker_only_when_asked() {
        use crate::codecs::jpeg::parse_header;
        use crate::core::source::RestartJpeg;

        let j = jpeg444();
        assert_eq!(j[j.len() - 2..], [0xff, 0xd9]);
        let hd = parse_header(&j).unwrap().unwrap();
        let segment = j.slice(hd.len..j.len() - 2);
        let block = |ends_marked| {
            let rj = Arc::new(RestartJpeg {
                header: j.slice(..hd.len),
                sof: hd.sof,
                segment: Size { w: 64, h: 64 },
                ends_marked,
                shift: 0,
            });
            decode(
                &Codec::RestartJpeg(rj),
                std::slice::from_ref(&segment),
                &req(64, 64, 0),
            )
        };
        let e = block(true).err().unwrap();
        assert_eq!(
            e.to_string(),
            "corrupt file: JPEG: block of 1 restart segments has 0 markers"
        );
        let Chunk::U8 { data: one, .. } = block(false).unwrap() else {
            panic!("RGB8 chunk");
        };
        let whole = decode(
            &jpeg(FrameRule::Exact),
            std::slice::from_ref(&j),
            &req(64, 64, 0),
        )
        .unwrap();
        let Chunk::U8 { data: whole, .. } = whole else {
            panic!("RGB8 chunk");
        };
        assert_eq!(one[..], whole[..]);
    }

    /// A level's own scale: its blocks decode at 1/2^shift of the frame `expect` gives, as the
    /// old NDPI and VMS readers decoded their 1/2, 1/4 and 1/8 levels; past 1/8 refused.
    #[test]
    fn restart_blocks_decode_at_the_level_scale() {
        use crate::codecs::{env::TestEnv, jpeg::parse_header};
        use crate::core::source::RestartJpeg;

        let j = jpeg444();
        let hd = parse_header(&j).unwrap().unwrap();
        let segment = j.slice(hd.len..);
        let block = |shift| {
            let rj = Arc::new(RestartJpeg {
                header: j.slice(..hd.len),
                sof: hd.sof,
                segment: Size { w: 64, h: 64 },
                ends_marked: false,
                shift,
            });
            decode(
                &Codec::RestartJpeg(rj),
                std::slice::from_ref(&segment),
                &req(64, 64, 0),
            )
        };
        let Chunk::U8 { data: full, .. } = block(0).unwrap() else {
            panic!("RGB8 chunk");
        };
        let t = TestEnv::new();
        assert_eq!(
            full[..],
            jpeg::decode_scaled(t.env(), &j, 1, JpegColor::Auto, None)
                .unwrap()
                .data[..]
        );
        for shift in 1..=3u8 {
            let c = block(shift).unwrap();
            let d = 1u32 << shift;
            assert_eq!(size(&c), (64 / d, 64 / d));
            // the block of segments is the whole image here: its DCT-scaled decode
            let Chunk::U8 { data, .. } = c else {
                panic!("RGB8 chunk");
            };
            assert_eq!(
                data[..],
                jpeg::decode_scaled(t.env(), &j, d, JpegColor::Auto, None)
                    .unwrap()
                    .data[..]
            );
        }
        let e = block(4).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
    }
}
