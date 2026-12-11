//! The codec set: the back-end of each codec, picked once, and the decode of every chunk.

use std::borrow::Cow;

use bytes::Bytes;

use crate::core::{
    chunk::Chunk,
    error::{CodecName, Error, InvalidRequest, Result, decode_err},
    geom::Size,
    log,
    pixel::SampleLayout,
    source::{
        Codec, DecodeCx, DecodeReq, Decoders, FrameInfo, FrameRule, J2kColor, RawLayout, SampleSpec,
    },
};

use super::{
    bmp::decode_bmp,
    check::check_size,
    env::{Env, Tile},
    fields::{le_i32, le_u16, le_u32},
    j2k, jpeg, jpegxr,
    png::decode_png,
    raw::{decode_raw, decode_zstd},
    rle::rle,
    samples::decode_tiff_samples,
    sniff,
    ycbcr::Tables,
};

/// Decode cost threshold for parallel decodes, in pixels per chunk.
pub(crate) const HEAVY_PIXELS: u64 = 256 * 1024;

/// [`HEAVY_PIXELS`] for JPEG 2000 chunks, several times slower to decode per pixel than JPEG:
/// a 256 x 256 one takes 0.7 to 1.6 ms.
pub(crate) const HEAVY_PIXELS_J2K: u64 = 64 * 1024;

/// [`HEAVY_PIXELS`] for TIFF samples coded with LZW or deflate: about 11 ns a pixel (a 750 x 32
/// deflate strip, 24,000 pixels, takes 0.27 ms), several times JPEG's. A strip of a strip TIFF
/// is then worth a pool hand-off, as one job a strip.
pub(crate) const HEAVY_PIXELS_SLOW: u64 = 16 * 1024;

/// [`HEAVY_PIXELS`] for Hamamatsu NGR (VMU) chunks: 16-bit samples narrowed to 8, a column
/// 64 rows high (200 x 64 on the bench's VMU map, about 8 us). A window of a VMU level is tens
/// of them; one job each ran 1.4 to 1.8 times faster than one thread.
pub(crate) const HEAVY_PIXELS_NGR: u64 = 8 * 1024;

/// The JPEG back-end an engine asks for. Both give the same pixels.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum JpegChoice {
    /// lamelle-jpeg, on every build.
    #[default]
    Auto,
    /// lamelle-jpeg (pure Rust).
    Rust,
    /// libjpeg-turbo: needs the feature `turbojpeg`.
    Turbo,
}

/// The JPEG 2000 back-end an engine asks for.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum J2kChoice {
    /// j2k, on every build.
    #[default]
    Auto,
    /// j2k (pure Rust).
    Rust,
    /// OpenJPEG: needs the feature `openjpeg`.
    OpenJpeg,
}

/// The back-ends of a codec set. `Auto` is the pure-Rust back-end on every build: a C back-end
/// decodes only when asked for by name, so a Cargo feature enabled anywhere in a dependency
/// graph never changes pixels.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CodecOptions {
    pub jpeg: JpegChoice,
    pub j2k: J2kChoice,
}

impl CodecOptions {
    #[must_use]
    pub fn jpeg(mut self, jpeg: JpegChoice) -> CodecOptions {
        self.jpeg = jpeg;
        self
    }

    #[must_use]
    pub fn j2k(mut self, j2k: J2kChoice) -> CodecOptions {
        self.j2k = j2k;
        self
    }
}

/// Decodes chunks: the back-end of each codec, picked once, and the YCbCr tables every decode
/// shares. The core holds it as `Arc<dyn Decoders>`.
pub(crate) struct CodecSet {
    turbo: bool,
    openjpeg: bool,
    tables: Box<Tables>,
}

impl CodecSet {
    /// The set of `opts`; [`Error::FeatureDisabled`] for a C back-end this build lacks.
    pub(crate) fn new(opts: CodecOptions) -> Result<CodecSet> {
        let turbo = match opts.jpeg {
            JpegChoice::Auto | JpegChoice::Rust => false,
            JpegChoice::Turbo if cfg!(feature = "turbojpeg") => true,
            JpegChoice::Turbo => return Err(Error::FeatureDisabled("turbojpeg")),
        };
        let openjpeg = match opts.j2k {
            J2kChoice::Auto | J2kChoice::Rust => false,
            J2kChoice::OpenJpeg if cfg!(feature = "openjpeg") => true,
            J2kChoice::OpenJpeg => return Err(Error::FeatureDisabled("openjpeg")),
        };
        Ok(CodecSet {
            turbo,
            openjpeg,
            tables: Box::new(Tables::new()),
        })
    }

    fn env<'a>(&'a self, cx: &DecodeCx<'a>) -> Env<'a> {
        Env {
            turbo: self.turbo,
            openjpeg: self.openjpeg,
            tables: &self.tables,
            bufs: cx.bufs,
            limits: cx.limits,
            // the executor does not tell yet whether a read is alone (DecodeCx has no field
            // for it): OpenJPEG decodes on the calling thread only
            cores: 1,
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
                let mut t = if shift == 0 {
                    jpeg::decode(env, data, tables, *color, declared)?
                } else {
                    jpeg::decode_reduced(env, data, tables, *color, shift, declared)?
                };
                if *invert {
                    // white is zero
                    t.data.iter_mut().for_each(|v| *v = 255 - *v);
                }
                fits(*frame, &t, req, name)?;
                t
            }
            Codec::JpegDeep {
                color,
                stored,
                frame,
            } => {
                let declared = Some(declared(*frame, expect));
                let t = jpeg::decode_deep(env, data, *color, u32::from(*stored), declared)?;
                fits(*frame, &t, req, name)?;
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
                    reduce: rj.shift,
                    expect: req.expect,
                    at: req.at,
                };
                let denom = 1 << rj.shift;
                let t = jpeg::decode_block(env, rj, parts, expect, denom, rj.ends_marked)?;
                fits(FrameRule::Exact, &t, &at, name)?;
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
                let t = if shift == 0 {
                    j2k::decode(env, data, ycbcr, declared)?
                } else {
                    j2k::decode_reduced(env, data, ycbcr, shift, declared)?
                };
                fits(*frame, &t, req, name)?;
                t
            }
            Codec::JpegXr { wide } => jpegxr::decode_rgb(env, data, w, h, *wide)?,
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
            Codec::Png => decode_png(env, data, w, h)?,
            Codec::Bmp => decode_bmp(env, data, w, h)?,
            Codec::Raw(layout) => decode_raw(env, *layout, data, w, h)?,
            Codec::Sniff { raw } => sniff::decode(env, data, expect, *raw)?,
            Codec::Custom(_) => unreachable!("decoded by its own decoder"),
            Codec::Planes(inner) => self.decode_planes(inner, parts, req, env)?,
            Codec::Items(_) => unreachable!("decoded as its inner codec"),
        };
        Ok(t)
    }

    /// Red, green and blue stored apart ([`Codec::Planes`]): each part decoded by `inner` as a
    /// grey image (R = G = B), the first sample of each pixel interleaved.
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
        let (w, h) = (req.expect.w, req.expect.h);
        check_size(name, u64::from(w), u64::from(h), env.limits)?;
        let plane = |p: &Bytes| self.decode_tile(inner, p, std::slice::from_ref(p), req, env);
        let (r, g, b) = (plane(r)?, plane(g)?, plane(b)?);
        if [&r, &g, &b].iter().any(|t| t.width < w || t.height < h) {
            return Err(decode_err(name, format!("a plane smaller than {w}x{h}")));
        }
        // within `decode_pixels` (above)
        let (w3, n) = (w as usize * 3, w as usize * h as usize * 3);
        let mut data = env.bufs.empty::<u8>(n);
        fn row(t: &Tile, y: usize, w3: usize) -> std::slice::Iter<'_, [u8; 3]> {
            t.data[y * t.width as usize * 3..][..w3]
                .as_chunks()
                .0
                .iter()
        }
        // a row at a time: filled, then each pixel written in place
        for y in 0..h as usize {
            let at = data.len();
            data.resize(at + w3, 0);
            let out = data[at..].as_chunks_mut::<3>().0;
            for (o, ((r, g), b)) in out
                .iter_mut()
                .zip(row(&r, y, w3).zip(row(&g, y, w3)).zip(row(&b, y, w3)))
            {
                *o = [r[0], g[0], b[0]];
            }
        }
        Ok(Tile::new(w, h, data))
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
fn fits(rule: FrameRule, t: &Tile, req: &DecodeReq, codec: CodecName) -> Result<()> {
    let d = 1u32 << req.reduce.min(3);
    let (w, h) = (req.expect.w / d, req.expect.h / d);
    let short = match rule {
        FrameRule::Exact | FrameRule::Within(_) => t.width < w || t.height < h,
        // not reached today, kept as the rule: the codecs that take a frame rule (`Jpeg`,
        // `JpegDeep`, `J2k`) refuse an empty frame in their decoders first (tests
        // `empty_frames_are_errors` in jpeg/decode.rs, `images_of_no_pixel_are_refused` in
        // j2k/codestream.rs), and VSI's `Sniff` does not come here: sniff.rs refuses its empty
        // tiles itself
        FrameRule::AtMost => t.width == 0 || t.height == 0,
    };
    if short {
        return Err(decode_err(
            codec,
            format!(
                "frame {}x{} at 1/{d} smaller than {w}x{h}",
                t.width, t.height
            ),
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

    fn can_reduce(&self, codec: &Codec, shift: u8) -> bool {
        if let Codec::Items(inner) = codec {
            return self.can_reduce(inner, shift);
        }
        // restart blocks (NDPI, VMS) are not reduced: no reduced read is planned
        // for them
        shift == 0 || (shift <= 3 && matches!(codec, Codec::Jpeg { .. } | Codec::J2k { .. }))
    }

    fn heavy_pixels(&self, codec: &Codec) -> u64 {
        match codec {
            Codec::Items(inner) => self.heavy_pixels(inner),
            Codec::J2k { .. } => HEAVY_PIXELS_J2K,
            Codec::Samples(spec) if matches!(spec.compression, 5 | 8 | 32946) => HEAVY_PIXELS_SLOW,
            Codec::Planes(inner) => self.heavy_pixels(inner),
            Codec::Raw(RawLayout::Ngr) => HEAVY_PIXELS_NGR,
            // decoded at memory speed: never worth a hand-off (MIRAX, the only
            // images of these codecs)
            Codec::Png | Codec::Bmp => u64::MAX,
            Codec::Custom(d) => d.heavy_pixels().unwrap_or(HEAVY_PIXELS),
            _ => HEAVY_PIXELS,
        }
    }

    fn name(&self, codec: &Codec) -> CodecName {
        match codec {
            Codec::Items(inner) => self.name(inner),
            Codec::Jpeg { .. } | Codec::JpegDeep { .. } | Codec::RestartJpeg(_) => CodecName::Jpeg,
            // VSI levels hold JPEG 2000 tiles; a decode error names what the bytes held
            Codec::J2k { .. } | Codec::Sniff { .. } => CodecName::J2k,
            Codec::JpegXr { .. } => CodecName::JpegXr,
            Codec::Samples(spec) => match spec.compression {
                5 => CodecName::Lzw,
                8 | 32946 => CodecName::Deflate,
                32773 => CodecName::PackBits,
                50000 => CodecName::Zstd,
                _ => CodecName::Raw,
            },
            Codec::DicomRle(_) => CodecName::Rle,
            Codec::Zstd { .. } => CodecName::Zstd,
            Codec::Png => CodecName::Png,
            Codec::Bmp => CodecName::Bmp,
            Codec::Raw(_) => CodecName::Raw,
            Codec::Custom(d) => d.name(),
            Codec::Planes(inner) => self.name(inner),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::core::{
        buf::BufPool,
        error::{ChunkAt, ErrorKind},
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
        let set = CodecSet::new(CodecOptions::default()).unwrap();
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

    /// `Auto` is the pure-Rust back-end on every build; a C back-end is used only when asked
    /// for, and refused by a build without it.
    #[test]
    fn options_pick_the_back_ends() {
        let set = CodecSet::new(CodecOptions::default()).unwrap();
        assert!(!set.turbo && !set.openjpeg);
        let turbo = CodecSet::new(CodecOptions {
            jpeg: JpegChoice::Turbo,
            ..CodecOptions::default()
        });
        assert_eq!(turbo.is_ok(), cfg!(feature = "turbojpeg"));
        if let Err(e) = turbo {
            assert!(matches!(e, Error::FeatureDisabled("turbojpeg")), "{e}");
        }
        let openjpeg = CodecSet::new(CodecOptions {
            j2k: J2kChoice::OpenJpeg,
            ..CodecOptions::default()
        });
        assert_eq!(openjpeg.is_ok(), cfg!(feature = "openjpeg"));
        if let Err(e) = openjpeg {
            assert!(matches!(e, Error::FeatureDisabled("openjpeg")), "{e}");
        }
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

    /// JPEG and JPEG 2000 decode reduced; the others refuse, before decoding, as a caller's
    /// error. Past 1/8 nothing reduces.
    #[test]
    fn only_jpeg_and_jpeg_2000_reduce() {
        let set = CodecSet::new(CodecOptions::default()).unwrap();
        let raw = Codec::Raw(RawLayout::Bgr { wide: false });
        let j2k = Codec::J2k {
            color: J2kColor::Rgb,
            frame: FrameRule::Exact,
        };
        let restart = Codec::RestartJpeg(Arc::new(crate::core::source::RestartJpeg {
            header: jpeg444(),
            sof: 0,
            segment: Size { w: 64, h: 64 },
            ends_marked: false,
            shift: 0,
        }));
        for shift in 1..=3 {
            assert!(set.can_reduce(&jpeg(FrameRule::Exact), shift));
            assert!(set.can_reduce(&j2k, shift));
            assert!(!set.can_reduce(&raw, shift));
            assert!(!set.can_reduce(&Codec::Png, shift));
            // NDPI and VMS blocks: no reduced read
            assert!(!set.can_reduce(&restart, shift));
        }
        assert!(set.can_reduce(&restart, 0));
        assert!(set.can_reduce(&raw, 0));
        assert!(!set.can_reduce(&jpeg(FrameRule::Exact), 4));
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

    /// A chunk stored in several ranges decodes as their bytes joined; none is an error.
    /// DICOM items: one filling the chunk, several, a last one cut at the chunk's end, a header
    /// cut short, a length near `u32::MAX`; decoded and probed as their inner codec, which
    /// reduces and names as it does.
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
        let set = CodecSet::new(CodecOptions::default()).unwrap();
        assert_eq!(
            set.probe(&items, std::slice::from_ref(&wrapped))
                .unwrap()
                .size,
            Size { w: 64, h: 64 }
        );
        assert!(set.can_reduce(&items, 2));
        assert!(!set.can_reduce(
            &Codec::Items(Arc::new(Codec::DicomRle(SampleLayout::RGB8))),
            1
        ));
        assert_eq!(set.name(&items), CodecName::Jpeg);
        assert_eq!(set.heavy_pixels(&items), HEAVY_PIXELS);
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
    /// the probe and the name are the first plane's.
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
        let set = CodecSet::new(CodecOptions::default()).unwrap();
        let info = set.probe(&planes, &[j.clone(), j.clone(), j]).unwrap();
        assert_eq!((info.size.w, info.size.h), (64, 64));
        assert_eq!(set.name(&planes), CodecName::Jpeg);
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
        let set = CodecSet::new(CodecOptions::default()).unwrap();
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

    /// Names for errors and metrics: the TIFF sample codecs by their compression.
    #[test]
    fn names() {
        let set = CodecSet::new(CodecOptions::default()).unwrap();
        let samples = |compression| {
            Codec::Samples(Arc::new(SampleSpec {
                compression,
                samples: crate::core::source::Samples {
                    per_pixel: 3,
                    bits: 8,
                    predictor: 1,
                    photometric: 2,
                    ycbcr: crate::core::source::Ycbcr::DEFAULT,
                    big_endian: false,
                },
            }))
        };
        for (c, want) in [
            (1, CodecName::Raw),
            (5, CodecName::Lzw),
            (8, CodecName::Deflate),
            (32946, CodecName::Deflate),
            (32773, CodecName::PackBits),
            (50000, CodecName::Zstd),
        ] {
            assert_eq!(set.name(&samples(c)), want);
        }
        assert_eq!(set.heavy_pixels(&samples(1)), HEAVY_PIXELS);
        for c in [5, 8, 32946] {
            assert_eq!(set.heavy_pixels(&samples(c)), HEAVY_PIXELS_SLOW);
            let planes = Codec::Planes(Arc::new(samples(c)));
            assert_eq!(set.heavy_pixels(&planes), HEAVY_PIXELS_SLOW);
        }
        assert_eq!(
            set.heavy_pixels(&Codec::Raw(RawLayout::Ngr)),
            HEAVY_PIXELS_NGR
        );
        let bgr = Codec::Raw(RawLayout::Bgr { wide: false });
        assert_eq!(set.heavy_pixels(&bgr), HEAVY_PIXELS);
        for c in [32773, 50000] {
            assert_eq!(set.heavy_pixels(&samples(c)), HEAVY_PIXELS);
        }
        let j2k = Codec::J2k {
            color: J2kColor::Rgb,
            frame: FrameRule::Exact,
        };
        assert_eq!(set.heavy_pixels(&j2k), HEAVY_PIXELS_J2K);
        assert_eq!(set.heavy_pixels(&Codec::Png), u64::MAX);
        assert_eq!(set.heavy_pixels(&Codec::Bmp), u64::MAX);
        // a format's own decoder says, or takes the default
        use crate::core::source::ChunkDecoder;

        struct Own(Option<u64>);
        impl ChunkDecoder for Own {
            fn probe(&self, _: &[Bytes]) -> Result<FrameInfo> {
                Err(decode_err(CodecName::Hulsken, "probe"))
            }
            fn decode(&self, _: &[Bytes], _: &DecodeReq, _: &DecodeCx<'_>) -> Result<Chunk> {
                Err(decode_err(CodecName::Hulsken, "decode"))
            }
            fn heavy_pixels(&self) -> Option<u64> {
                self.0
            }
            fn name(&self) -> CodecName {
                CodecName::Png
            }
        }
        assert_eq!(set.heavy_pixels(&Codec::Custom(Arc::new(Own(Some(1))))), 1);
        assert_eq!(
            set.heavy_pixels(&Codec::Custom(Arc::new(Own(None)))),
            HEAVY_PIXELS
        );
        // and names its codec
        assert_eq!(
            set.name(&Codec::Custom(Arc::new(Own(None)))),
            CodecName::Png
        );
        assert_eq!(
            set.name(&Codec::DicomRle(SampleLayout::RGB8)),
            CodecName::Rle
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
            jpeg::decode_scaled(t.env(), &j, 1, None).unwrap().data[..]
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
                jpeg::decode_scaled(t.env(), &j, d, None).unwrap().data[..]
            );
        }
        let e = block(4).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
    }

    /// Restart segments of one image decode as the blocks they make: the segments of a block
    /// joined behind the header, decoded as one frame, equal to the same pixels of the whole
    /// image (4:4:4, so no chroma is shared across a segment edge).
    #[cfg(feature = "turbojpeg")]
    #[test]
    fn restart_blocks_decode_as_the_whole_image() {
        use crate::codecs::jpeg::{markers, parse_header};
        use crate::core::source::RestartJpeg;

        use super::super::jpeg::testing::restart_stream;
        let (w, h) = (64u32, 32u32);
        // one restart interval an MCU row: segments of 64 x 8
        let j = restart_stream(w as usize, h as usize);
        let hd = parse_header(&j).unwrap().unwrap();
        let header = Bytes::copy_from_slice(&j[..hd.len]);
        let ends: Vec<usize> = markers(&j[hd.len..], false)
            .map(|i| hd.len + i + 1)
            .collect();
        assert_eq!(ends.len(), 4);
        let rj = Arc::new(RestartJpeg {
            header,
            sof: hd.sof,
            segment: Size { w, h: 8 },
            ends_marked: true,
            shift: 0,
        });
        let whole = decode(
            &jpeg(FrameRule::Exact),
            &[Bytes::from(j.clone())],
            &req(w, h, 0),
        )
        .unwrap();
        let Chunk::U8 { data: whole, .. } = whole else {
            panic!()
        };
        // rows 1 and 2 of segments, as two parts and as one
        let segs = [j[ends[0]..ends[1]].to_vec(), j[ends[1]..ends[2]].to_vec()];
        let one: Vec<u8> = segs.concat();
        for parts in [
            vec![Bytes::from(segs[0].clone()), Bytes::from(segs[1].clone())],
            vec![Bytes::from(one)],
        ] {
            let c = decode(&Codec::RestartJpeg(rj.clone()), &parts, &req(w, 16, 0)).unwrap();
            let Chunk::U8 { data, .. } = c else { panic!() };
            let row = w as usize * 3;
            assert_eq!(data[..], whole[8 * row..24 * row]);
        }
        // a block that does not hold the segments it should
        let e = decode(
            &Codec::RestartJpeg(rj),
            &[Bytes::from(segs[0].clone())],
            &req(w, 16, 0),
        );
        assert!(e.is_err());
    }
}
