//! Uncompressed samples, and Zstandard-compressed ones: Zeiss CZI subblocks (BGR24, or BGR48
//! reduced to its high bytes as OpenSlide does; Zstandard v0, or v1 with its header and the
//! optional HiLo byte packing) and uncompressed DICOM frames (8 or 16 bits, grey or RGB,
//! interleaved or planar).

use crate::core::{
    buf::{BufPool, PoolBuf, append_with},
    cursor::{to_usize, wide},
    error::{CodecName, CorruptKind, Result, bail, corrupt, decode_err},
    limits::Limits,
    simd::bgr8_to_rgb8,
    source::RawLayout,
};

use super::{
    check::check_size,
    env::{Env, Tile},
    expand::gray_to_rgb,
    zstandard,
};

/// Bits of a DICOM frame's samples, as the DICOM driver passes them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Samples {
    components: u32,
    allocated: u32,
    stored: u32,
}

impl Samples {
    /// Bytes of a pixel.
    fn frame_bytes(self) -> u64 {
        u64::from(self.components) * u64::from(self.allocated) / 8
    }
}

/// The DICOM layouts the reader opens: 8-bit RGB or grey, or 16-bit allocated samples of
/// 1 to 16 stored bits; anything else is a decode error (the reader refused it at open).
fn dicom_samples(layout: RawLayout) -> Result<Option<(Samples, bool)>> {
    let RawLayout::Dicom {
        components,
        allocated,
        stored,
        planar,
    } = layout
    else {
        return Ok(None);
    };
    let ok = matches!(components, 1 | 3)
        && (allocated == 8 || (allocated == 16 && (1..=16).contains(&stored)));
    if !ok {
        return Err(decode_err(
            CodecName::Raw,
            format!("unsupported: {components} samples of {allocated} bits ({stored} stored)"),
        ));
    }
    let samples = Samples {
        components: u32::from(components),
        allocated: u32::from(allocated),
        stored: if allocated == 8 { 8 } else { u32::from(stored) },
    };
    Ok(Some((samples, planar)))
}

/// The CZI subblock size check: no codec names it.
fn check_subblock(limits: &Limits, w: u32, h: u32) -> Result<()> {
    let (w, h) = (u64::from(w), u64::from(h));
    let max = limits.decode_pixels;
    match w.checked_mul(h) {
        Some(n) if n <= max => Ok(()),
        _ => bail!(Other, "CZI: subblock of {w}x{h} pixels, more than {max}"),
    }
}

/// Uncompressed samples of `layout` to a `w` x `h` RGB tile.
pub(crate) fn decode_raw(
    env: Env<'_>,
    layout: RawLayout,
    data: &[u8],
    w: u32,
    h: u32,
) -> Result<Tile> {
    match layout {
        RawLayout::Bgr { wide } => {
            check_subblock(env.limits, w, h)?;
            let bpp = if wide { 6 } else { 3 };
            let n = w as usize * h as usize * bpp;
            if data.len() != n {
                bail!(
                    Inconsistent,
                    "CZI: {} bytes for a {}x{} subblock",
                    data.len(),
                    w,
                    h
                );
            }
            Ok(Tile::new(w, h, to_rgb(env.bufs, data, wide)))
        }
        RawLayout::Ngr => {
            check_size(CodecName::Raw, u64::from(w), u64::from(h), env.limits)?;
            // within the decode limit, past usize on a 32-bit target
            let px = u64::from(w) * u64::from(h);
            let n = to_usize(px.saturating_mul(3))?;
            if wide(data.len()) != px.saturating_mul(6) {
                bail!(
                    Inconsistent,
                    "VMU: NGR tile of {} bytes, expected {}",
                    data.len(),
                    px.saturating_mul(6)
                );
            }
            let mut out = env.bufs.empty::<u8>(n);
            append_with(&mut out, n, 1, |at, o| {
                for (o, &s) in o.iter_mut().zip(data[2 * at..].as_chunks::<2>().0) {
                    *o = (u16::from_le_bytes(s) >> 4) as u8;
                }
            });
            Ok(Tile::new(w, h, out))
        }
        RawLayout::Dicom { .. } => {
            let Some((samples, planar)) = dicom_samples(layout)? else {
                unreachable!("a DICOM layout");
            };
            check_size(CodecName::Raw, u64::from(w), u64::from(h), env.limits)?;
            // within the decode limit, past usize on a 32-bit target
            let px = u64::from(w) * u64::from(h);
            let n = to_usize(px)?;
            let len = to_usize(px.saturating_mul(samples.frame_bytes()))?;
            if data.len() < len {
                return Err(corrupt(CorruptKind::Truncated, "DICOM: short native frame"));
            }
            Ok(Tile::new(
                w,
                h,
                native(env.bufs, &data[..len], n, samples, planar),
            ))
        }
    }
}

/// Zstandard-compressed samples of `layout` (CZI compression 5, or 6 with `czi_header`) to a
/// `w` x `h` RGB tile.
pub(crate) fn decode_zstd(
    env: Env<'_>,
    czi_header: bool,
    layout: RawLayout,
    data: &[u8],
    w: u32,
    h: u32,
) -> Result<Tile> {
    let RawLayout::Bgr { wide } = layout else {
        return Err(decode_err(
            CodecName::Zstd,
            "unsupported: Zstandard DICOM samples",
        ));
    };
    check_size(CodecName::Zstd, u64::from(w), u64::from(h), env.limits)?;
    let bpp = if wide { 6 } else { 3 };
    let n = w as usize * h as usize * bpp;
    let raw = if !czi_header {
        zstandard::exact(data, n)?
    } else {
        // header: its length (1 or 3), then chunk type 1 and the HiLo flag
        let (hilo, body) = match data {
            [1, rest @ ..] => (false, rest),
            [3, 1, flags, rest @ ..] => (flags & 1 == 1, rest),
            _ => return Err(decode_err(CodecName::Zstd, "CZI: bad zstd v1 header")),
        };
        if hilo {
            unpack_hilo(&zstandard::exact(body, n)?)?
        } else {
            zstandard::exact(body, n)?
        }
    };
    Ok(Tile::new(w, h, to_rgb(env.bufs, &raw, wide)))
}

/// HiLo packing: the low bytes of the 16-bit values first, then the high bytes.
fn unpack_hilo(packed: &[u8]) -> Result<Vec<u8>> {
    if !packed.len().is_multiple_of(2) {
        return Err(decode_err(
            CodecName::Zstd,
            "CZI: HiLo packing of an odd length",
        ));
    }
    let (lo, hi) = packed.split_at(packed.len() / 2);
    let mut out = vec![0u8; packed.len()];
    for ((o, &l), &h) in out.as_chunks_mut::<2>().0.iter_mut().zip(lo).zip(hi) {
        *o = [l, h];
    }
    Ok(out)
}

/// BGR24 or BGR48 (little-endian, the high byte kept, as OpenSlide) to RGB.
fn to_rgb(bufs: &BufPool, samples: &[u8], wide: bool) -> PoolBuf<u8> {
    let step = if wide { 6 } else { 3 };
    let n = samples.len() / step * 3;
    let mut out = bufs.empty::<u8>(n);
    append_with(&mut out, n, 3, |at, o| {
        if !wide {
            bgr8_to_rgb8(&samples[at..], o);
            return;
        }
        let px = samples[at / 3 * step..].as_chunks::<6>().0;
        for (o, p) in o.as_chunks_mut::<3>().0.iter_mut().zip(px) {
            *o = [p[5], p[3], p[1]];
        }
    });
    out
}

/// An uncompressed frame of `n` pixels into RGB: 16-bit samples (little endian) keep their
/// BitsStored low bits, shifted down to 8 bits (`v >> (stored - 8)`); grey is repeated in R, G
/// and B. 8-bit RGB is copied as it is.
fn native(bufs: &BufPool, data: &[u8], n: usize, s: Samples, planar: bool) -> PoolBuf<u8> {
    let wide;
    let data = if s.allocated == 16 {
        let mask = (1u32 << s.stored) - 1;
        let shift = s.stored.saturating_sub(8);
        wide = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| ((u32::from(u16::from_le_bytes(b)) & mask) >> shift) as u8)
            .collect::<Vec<u8>>();
        &wide[..]
    } else {
        data
    };
    match (s.components, planar) {
        (1, _) => {
            let mut out = vec![0u8; data.len() * 3];
            gray_to_rgb(data, 0, &mut out);
            PoolBuf::detached(out)
        }
        (_, true) => {
            PoolBuf::detached(interleave(&data[..n], &data[n..2 * n], &data[2 * n..3 * n]))
        }
        _ => bufs.pixels_from(&data[..n * 3]),
    }
}

/// Three planes of a component each into RGB.
pub(super) fn interleave(r: &[u8], g: &[u8], b: &[u8]) -> Vec<u8> {
    let n = r.len().min(g.len()).min(b.len());
    let mut out = vec![0u8; n * 3];
    for (((o, &r), &g), &b) in out.as_chunks_mut::<3>().0.iter_mut().zip(r).zip(g).zip(b) {
        *o = [r, g, b];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;

    use crate::codecs::{
        env::{TestEnv, TestTile},
        expand::best_us,
    };

    fn bytes(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i as u32 * 131 + 17) as u8).collect()
    }

    fn old_hilo(packed: &[u8]) -> Vec<u8> {
        let (lo, hi) = packed.split_at(packed.len() / 2);
        let mut out = Vec::with_capacity(packed.len());
        for (l, h) in lo.iter().zip(hi) {
            out.extend_from_slice(&[*l, *h]);
        }
        out
    }

    fn old_interleave(r: &[u8], g: &[u8], b: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(r.len() * 3);
        for ((&r, &g), &b) in r.iter().zip(g).zip(b) {
            out.extend_from_slice(&[r, g, b]);
        }
        out
    }

    fn old_bgr48(samples: &[u8]) -> Vec<u8> {
        samples
            .as_chunks::<6>()
            .0
            .iter()
            .flat_map(|p| [p[5], p[3], p[1]])
            .collect()
    }

    /// Every length up to 64, odd ones too, and unequal planes: the loops against the ones they
    /// replace.
    #[test]
    fn loops_match_the_former_ones() {
        let src = bytes(700);
        let pool = BufPool::new(1 << 20);
        for n in (0..=64).chain([127, 255, 301, 513]) {
            let s = &src[..n];
            if n % 2 == 0 {
                assert_eq!(unpack_hilo(s).unwrap(), old_hilo(s), "hilo {n}");
            } else {
                assert!(unpack_hilo(s).is_err());
            }
            let (a, b, c) = (&s[..n / 3], &s[..n / 3 + n % 2], &src[10..10 + n / 3]);
            assert_eq!(interleave(a, b, c), old_interleave(a, b, c), "planes {n}");
            let want = old_bgr48(s);
            assert_eq!(&to_rgb(&pool, s, true)[..], &want[..], "bgr48 {n}");
        }
    }

    /// The old loops against the new on a 512 x 512 tile. Run, not asserted.
    #[test]
    #[ignore = "timing"]
    fn timing() {
        let n = 512 * 512;
        let s = bytes(n * 6);
        let pool = BufPool::new(64 << 20);
        let t = best_us(|| {
            black_box(old_hilo(black_box(&s)));
        });
        let u = best_us(|| {
            black_box(unpack_hilo(black_box(&s)).unwrap());
        });
        println!("hilo old {t:.1} new {u:.1} us");
        let t = best_us(|| {
            black_box(old_bgr48(black_box(&s)));
        });
        let u = best_us(|| {
            black_box(to_rgb(&pool, black_box(&s), true));
        });
        println!("bgr48 old {t:.1} new(to_rgb) {u:.1} us");
        let (a, b, c) = (&s[..n], &s[n..2 * n], &s[2 * n..3 * n]);
        let t = best_us(|| {
            black_box(old_interleave(black_box(a), b, c));
        });
        let u = best_us(|| {
            black_box(interleave(black_box(a), b, c));
        });
        println!("interleave old {t:.1} new {u:.1} us");
        let t = best_us(|| {
            black_box(
                black_box(&s[..n])
                    .iter()
                    .flat_map(|&v| [v, v, v])
                    .collect::<Vec<u8>>(),
            );
        });
        let u = best_us(|| {
            let mut o = vec![0u8; n * 3];
            gray_to_rgb(black_box(&s[..n]), 0, &mut o);
            black_box(o);
        });
        println!("gray old {t:.1} new {u:.1} us");
    }

    /// NGR samples keep their bits 4 to 11; a tile of another length is refused.
    #[test]
    fn ngr_samples_keep_bits_4_to_11() {
        let t = TestEnv::new();
        let mut b = Vec::new();
        for v in [0x0ff0u16, 0xfedc, 0x8001] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        let tile = decode_raw(t.env(), RawLayout::Ngr, &b, 1, 1).unwrap();
        assert_eq!(tile.data[..], [0xff, 0xed, 0x00]);
        assert_eq!(
            decode_raw(t.env(), RawLayout::Ngr, &b[1..], 1, 1)
                .err()
                .unwrap()
                .to_string(),
            "corrupt file: VMU: NGR tile of 5 bytes, expected 6"
        );
    }

    const PIXEL_BGR24: i32 = 3;
    const PIXEL_BGR48: i32 = 4;
    const COMPRESSION_NONE: i32 = 0;
    const COMPRESSION_ZSTD0: i32 = 5;
    const COMPRESSION_ZSTD1: i32 = 6;

    /// What the decode reads of a CZI subblock.
    #[derive(Debug)]
    struct Subblock {
        pixel_type: i32,
        compression: i32,
        w: u32,
        h: u32,
    }

    fn sb(pixel_type: i32, compression: i32, w: u32, h: u32) -> Subblock {
        Subblock {
            pixel_type,
            compression,
            w,
            h,
        }
    }

    /// The decode of a subblock, through the codecs a CZI level lists.
    fn decode(sb: &Subblock, data: &[u8]) -> Result<TestTile> {
        let t = TestEnv::new();
        let layout = RawLayout::Bgr {
            wide: sb.pixel_type == PIXEL_BGR48,
        };
        match sb.compression {
            COMPRESSION_NONE => decode_raw(t.env(), layout, data, sb.w, sb.h),
            c => decode_zstd(t.env(), c == COMPRESSION_ZSTD1, layout, data, sb.w, sb.h),
        }
        .map(TestTile::from)
    }

    #[test]
    fn uncompressed_and_zstd() {
        let bgr = [1u8, 2, 3, 4, 5, 6];
        let t = decode(&sb(PIXEL_BGR24, COMPRESSION_NONE, 2, 1), &bgr).unwrap();
        assert_eq!(t.data, [3, 2, 1, 6, 5, 4]);
        assert_eq!(
            decode(&sb(PIXEL_BGR24, COMPRESSION_NONE, 2, 1), &bgr[..5])
                .err()
                .unwrap()
                .to_string(),
            "corrupt file: CZI: 5 bytes for a 2x1 subblock"
        );
        let z = zstd::bulk::compress(&bgr, 3).unwrap();
        let t = decode(&sb(PIXEL_BGR24, COMPRESSION_ZSTD0, 2, 1), &z).unwrap();
        assert_eq!(t.data, [3, 2, 1, 6, 5, 4]);
        // too much data for the subblock: refused, not grown (each decoder words it its way)
        let e = decode(&sb(PIXEL_BGR24, COMPRESSION_ZSTD0, 1, 1), &z)
            .err()
            .unwrap()
            .to_string();
        assert!(
            e.to_lowercase()
                .starts_with("zstandard decode error: destination buffer is too small"),
            "{e}"
        );
        let mut v1 = vec![1u8];
        v1.extend_from_slice(&z);
        assert_eq!(
            decode(&sb(PIXEL_BGR24, COMPRESSION_ZSTD1, 2, 1), &v1)
                .unwrap()
                .data[0],
            3
        );
        assert_eq!(
            decode(&sb(PIXEL_BGR24, COMPRESSION_ZSTD1, 2, 1), &[2, 1, 0])
                .err()
                .unwrap()
                .to_string(),
            "Zstandard decode error: CZI: bad zstd v1 header"
        );
        assert_eq!(
            decode(&sb(PIXEL_BGR24, COMPRESSION_ZSTD1, 2, 1), &[])
                .err()
                .unwrap()
                .to_string(),
            "Zstandard decode error: CZI: bad zstd v1 header"
        );
    }

    #[test]
    fn bgr48_high_bytes_and_hilo() {
        // one pixel B = 0x0102, G = 0x0304, R = 0x0506
        let le = [0x02u8, 0x01, 0x04, 0x03, 0x06, 0x05];
        let t = decode(&sb(PIXEL_BGR48, COMPRESSION_NONE, 1, 1), &le).unwrap();
        assert_eq!(t.data, [5, 3, 1]);
        // HiLo: low bytes, then high bytes
        let packed = [0x02u8, 0x04, 0x06, 0x01, 0x03, 0x05];
        let mut v1 = vec![3u8, 1, 1];
        v1.extend_from_slice(&zstd::bulk::compress(&packed, 3).unwrap());
        let t = decode(&sb(PIXEL_BGR48, COMPRESSION_ZSTD1, 1, 1), &v1).unwrap();
        assert_eq!(t.data, [5, 3, 1]);
        // the flag off: bytes as stored
        v1[2] = 0;
        let t = decode(&sb(PIXEL_BGR48, COMPRESSION_ZSTD1, 1, 1), &v1).unwrap();
        assert_eq!(t.data, [5, 1, 4]);
    }

    /// An uncompressed DICOM frame of 2 x 1 pixels.
    fn dicom(layout: RawLayout, data: &[u8]) -> Result<TestTile> {
        let t = TestEnv::new();
        decode_raw(t.env(), layout, data, 2, 1).map(TestTile::from)
    }

    fn dcm(components: u8, allocated: u8, stored: u8) -> RawLayout {
        RawLayout::Dicom {
            components,
            allocated,
            stored,
            planar: false,
        }
    }

    #[test]
    fn native_16_bit_frames_keep_bits_stored() {
        // RGB, 12 bits stored, the 4 bits above them set: masked off, then shifted down by 4
        let rgb12 = [0x0000u16, 0x0010, 0x0abc, 0x0fff, 0x0123, 0x0800];
        let raw: Vec<u8> = rgb12
            .iter()
            .flat_map(|v| (v | 0xf000).to_le_bytes())
            .collect();
        let t = dicom(dcm(3, 16, 12), &raw).unwrap();
        assert_eq!(t.data, [0x00, 0x01, 0xab, 0xff, 0x12, 0x80]);
        // a frame one byte short is an error; bytes past the frame are ignored
        let e = dicom(dcm(3, 16, 12), &raw[..11]).err().unwrap().to_string();
        assert!(e.contains("short native frame"), "{e}");
        let mut long = raw.clone();
        long.extend_from_slice(&[0xff; 7]);
        assert_eq!(dicom(dcm(3, 16, 12), &long).unwrap().data, t.data);
        // grey, 16 bits: the high byte, in R, G and B
        let raw: Vec<u8> = [0x1234u16, 0xfedc]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let t = dicom(dcm(1, 16, 16), &raw).unwrap();
        assert_eq!(t.data, [0x12, 0x12, 0x12, 0xfe, 0xfe, 0xfe]);
        // grey, 6 bits stored: kept as they are, the bits above them masked off
        let raw: Vec<u8> = [0xffc5u16, 0x003f]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let t = dicom(dcm(1, 16, 6), &raw).unwrap();
        assert_eq!(t.data, [0x05, 0x05, 0x05, 0x3f, 0x3f, 0x3f]);
        // grey, 8 bits
        let t = dicom(dcm(1, 8, 8), &[7, 200]).unwrap();
        assert_eq!(t.data, [7, 7, 7, 200, 200, 200]);
    }

    #[test]
    fn unsupported_dicom_layouts_are_refused() {
        for l in [
            dcm(3, 32, 16),
            dcm(3, 16, 17),
            dcm(3, 16, 0),
            dcm(2, 8, 8),
            dcm(4, 8, 8),
        ] {
            let e = dicom(l, &[0; 64]).err().unwrap().to_string();
            assert!(e.contains("unsupported"), "{l:?}: {e}");
        }
    }

    #[test]
    fn large_subblocks_are_refused() {
        let e = decode(&sb(PIXEL_BGR24, COMPRESSION_NONE, 1 << 20, 1 << 20), &[])
            .err()
            .unwrap()
            .to_string();
        assert!(
            e.ends_with("1048576x1048576 pixels, more than 134217728"),
            "{e}"
        );
        assert!(!e.contains("Zstandard"), "{e}");
    }
}
