//! The pure-Rust JPEG back-end, zune-jpeg in strict mode, and the scan-length check that keeps
//! it from decoding a whole declared frame out of a few bytes.

use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
use zune_jpeg::JpegDecoder;

use crate::core::error::{CodecName, CorruptKind, Result, corrupt, decode_err};

use super::super::{
    check::check_frame,
    env::{Env, Tile},
};

/// A complete stream decoded by zune-jpeg; `declared` as for [`super::decode`].
pub(super) fn decode_stream_zune(
    env: Env<'_>,
    stream: &[u8],
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    // strict: a stream that ends early or holds a stray marker is an error, as libjpeg-turbo's
    // warnings are. Lenient, zune-jpeg filled the rest of the frame and returned Ok, after
    // decoding all of it: a 2 KiB stream declaring 40417x2064 pixels cost a full decode.
    let opts = DecoderOptions::new_fast()
        .jpeg_set_out_colorspace(ColorSpace::RGB)
        .set_max_width(1 << 20)
        .set_max_height(1 << 20)
        .set_strict_mode(true);
    let mut dec = JpegDecoder::new_with_options(ZCursor::new(stream), opts);
    dec.decode_headers()
        .map_err(|e| decode_err(CodecName::Jpeg, format!("JPEG: {e:?}")))?;
    let (w, h) = dec
        .dimensions()
        .ok_or_else(|| decode_err(CodecName::Jpeg, "JPEG: no frame"))?;
    check_frame(CodecName::Jpeg, w as u64, h as u64, declared, env.limits)?;
    check_scan_data(stream)?;
    // zeroed, not recycled: strict mode refuses the streams known to leave pixels unwritten
    // (cut short, fewer components than the colour space), but zune-jpeg does not promise to
    // write every pixel, and what it leaves must not be another slide's pixels
    let mut out = vec![0u8; w * h * 3];
    dec.decode_into(&mut out)
        .map_err(|e| decode_err(CodecName::Jpeg, format!("JPEG: {e:?}")))?;
    Ok(Tile::vec(w as u32, h as u32, out))
}

/// Refuses a sequential Huffman stream (SOF0, SOF1) one of whose scans has fewer entropy-coded
/// bytes than its blocks need: zune-jpeg, strict or not, ends a scan at the first marker (an EOI
/// a few bytes in) and decodes the rest of the frame as zeros, a whole declared frame from a few
/// KiB (libjpeg-turbo refuses those streams). Each block of a scan codes its DC difference and
/// at least one AC symbol (an EOB, or the coefficients up to the 63rd): at least the shortest
/// code of its DC table plus the shortest of its AC table, 2 bits when the stream does not
/// define them. Restart markers, stuffed bytes and padding only add bytes. Progressive streams
/// are not bounded here (an EOB run codes thousands of blocks in a few bits), nor are lossless
/// and arithmetic-coded ones (zune-jpeg does not decode them).
pub(super) fn check_scan_data(s: &[u8]) -> Result<()> {
    /// The frame: width, height, components (id, H, V).
    type Frame = (u64, u64, Vec<(u8, u64, u64)>);
    let mut frame: Option<Frame> = None;
    // shortest code of each Huffman table [DC, AC][id]: 1 bit until a DHT defines it
    let mut shortest = [[1u64; 4]; 2];
    let mut i = 2;
    if !s.starts_with(&[0xff, 0xd8]) {
        return Ok(());
    }
    loop {
        // markers may be preceded by any number of FF fill bytes
        while s.get(i) == Some(&0xff) && s.get(i + 1) == Some(&0xff) {
            i += 1;
        }
        // bytes between segments are skipped up to the next marker, as the decoders do
        // (libjpeg-turbo warns, "extraneous bytes before marker")
        if s.get(i).is_some_and(|&b| b != 0xff) {
            match memchr::memchr(0xff, &s[i..]) {
                Some(k) => i += k,
                None => return Ok(()),
            }
            continue;
        }
        let Some(&[0xff, m]) = s.get(i..i + 2) else {
            return Ok(());
        };
        if m == 0xd9 {
            return Ok(());
        }
        if m == 0xd8 || (0xd0..=0xd7).contains(&m) || m == 0x01 {
            i += 2;
            continue;
        }
        let Some(len) = s
            .get(i + 2..i + 4)
            .map(|l| usize::from(u16::from_be_bytes([l[0], l[1]])))
            .filter(|&l| l >= 2 && i + 2 + l <= s.len())
        else {
            return Ok(());
        };
        let p = &s[i + 4..i + 2 + len];
        match m {
            0xc0 | 0xc1 => {
                let Some(&[_, h0, h1, w0, w1, n]) = p.get(..6) else {
                    return Ok(());
                };
                let comps = p[6..]
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .take(usize::from(n))
                    .map(|&[id, hv, _]| (id, u64::from(hv >> 4).max(1), u64::from(hv & 15).max(1)))
                    .collect();
                frame = Some((
                    u64::from(u16::from_be_bytes([w0, w1])),
                    u64::from(u16::from_be_bytes([h0, h1])),
                    comps,
                ));
            }
            // progressive, lossless, arithmetic: not bounded here
            0xc2..=0xcf if !matches!(m, 0xc4 | 0xc8 | 0xcc) => return Ok(()),
            0xc4 => {
                let mut t = p;
                while let [tc_th, rest @ ..] = t {
                    let Some(counts) = rest.get(..16) else {
                        return Ok(());
                    };
                    let (class, id) = (usize::from(tc_th >> 4), usize::from(tc_th & 15));
                    let Some(slot) = shortest.get_mut(class).and_then(|c| c.get_mut(id)) else {
                        return Ok(());
                    };
                    *slot = counts
                        .iter()
                        .position(|&c| c > 0)
                        .map_or(1, |k| k as u64 + 1);
                    let symbols: usize = counts.iter().map(|&c| usize::from(c)).sum();
                    t = rest.get(16 + symbols..).unwrap_or_default();
                }
            }
            0xda => {
                let Some((w, h, comps)) = &frame else {
                    return Ok(());
                };
                let (w, h) = (*w, *h);
                let hmax = comps.iter().map(|c| c.1).max().unwrap_or(1);
                let vmax = comps.iter().map(|c| c.2).max().unwrap_or(1);
                let n = usize::from(p.first().copied().unwrap_or(0));
                let Some(&[ss, se, _]) = p.get(1 + 2 * n..4 + 2 * n) else {
                    return Ok(());
                };
                let (mut blocks, mut bits) = (0u64, 0u64);
                for &[id, tables] in p[1..1 + 2 * n].as_chunks::<2>().0 {
                    let Some(&(_, ch, cv)) = comps.iter().find(|c| c.0 == id) else {
                        return Ok(());
                    };
                    let (dc, ac) = (usize::from(tables >> 4), usize::from(tables & 15));
                    let (Some(&dc), Some(&ac)) = (shortest[0].get(dc), shortest[1].get(ac)) else {
                        return Ok(());
                    };
                    let b = if n == 1 {
                        // a component alone: its own blocks
                        (w * ch).div_ceil(hmax).div_ceil(8) * (h * cv).div_ceil(vmax).div_ceil(8)
                    } else {
                        // interleaved: H x V blocks an MCU
                        w.div_ceil(8 * hmax) * h.div_ceil(8 * vmax) * ch * cv
                    };
                    let per = if ss == 0 { dc } else { 0 } + if se > 0 { ac } else { 0 };
                    blocks += b;
                    bits += b * per;
                }
                let start = i + 2 + len;
                let end = scan_end(s, start);
                let have = (end - start) as u64;
                if have * 8 < bits {
                    return Err(corrupt(
                        CorruptKind::Truncated,
                        format!(
                            "JPEG: {have} bytes of scan data for {blocks} blocks, which take at \
                         least {} bytes",
                            bits.div_ceil(8)
                        ),
                    ));
                }
                i = end;
                continue;
            }
            _ => {}
        }
        i += 2 + len;
    }
}

/// Where the entropy-coded data starting at `start` ends: at the first marker other than a
/// restart marker (an 0xFF followed by neither a stuffed 0x00 nor RST0-RST7), or at the end.
fn scan_end(s: &[u8], start: usize) -> usize {
    let data = &s[start..];
    memchr::memchr_iter(0xff, data)
        .find(|&k| !matches!(data.get(k + 1), Some(0x00 | 0xd0..=0xd7)))
        .map_or(s.len(), |k| start + k)
}
