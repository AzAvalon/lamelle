//! JPEG 2000 frames and tiles (raw codestreams or JP2), decoded by lamelle-j2k (pure Rust). The checks
//! of the main header run before it allocates.

use lamelle_j2k::Region;

use crate::core::{
    error::{CodecName, Limit, Result, decode_err},
    geom::Rect,
    limits::Limits,
};

use super::{
    super::{
        check::check_frame,
        env::{Env, Tile, clip},
        fields::{be_u32, be_u64},
        jpeg::box_downscale,
    },
    rust,
};

/// Decodes to RGB. `ycbcr`: the components are Y, Cb, Cr without a codestream colour transform
/// (Aperio 33003), convert them. `declared`: the image size the container gives the codestream
/// (a TIFF tile, a DICOM frame), if any; a SIZ marker declaring more is refused before decoding
/// ([`check_frame`]).
pub(crate) fn decode(
    env: Env<'_>,
    data: &[u8],
    ycbcr: bool,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    check(env.limits, data, declared)?;
    backend(env, data, ycbcr, 0, declared)
}

/// j2k at 1/2^`reduce` of the resolution (`reduce` wavelet levels skipped).
fn backend(
    env: Env<'_>,
    data: &[u8],
    ycbcr: bool,
    reduce: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    rust::decode(env, data, ycbcr, reduce, declared)
}

/// [`decode`] at 1/2^`shift` of the resolution (`shift` 0 to 3; sizes round up): the decoder
/// skips the finest wavelet levels, as many as the codestream has. The rest of the reduction is
/// a box average of the decoded pixels. `declared` is the full-resolution size, as for
/// [`decode`].
pub(crate) fn decode_reduced(
    env: Env<'_>,
    data: &[u8],
    ycbcr: bool,
    shift: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    let shift = shift.min(3);
    if shift == 0 {
        return decode(env, data, ycbcr, declared);
    }
    check(env.limits, data, declared)?;
    // the main header's wavelet levels: a tile-part header may still have fewer, which the
    // decoders refuse (decoded whole then)
    let r = decompositions(data).unwrap_or(0).min(shift);
    if r > 0
        && let Ok(t) = backend(env, data, ycbcr, r, declared)
    {
        return Ok(reduce(t, shift - r));
    }
    Ok(reduce(backend(env, data, ycbcr, 0, declared)?, shift))
}

/// [`decode_reduced`] of `region` only, in the pixels of the picture at 1/2^`shift` (`shift` 0
/// to 3): the pixels of the region cut to the picture, each as the whole decode gives it, and
/// the size of the whole picture, which the caller checks as it checks a whole decode. The
/// decoder reads and decodes only the code-blocks of the region when the main header has
/// `shift` wavelet levels and the image starts on a multiple of 2^`shift` with no subsampled
/// component (the reduced pixels of a region then lie where the whole picture has them);
/// otherwise, or when that decode fails or gives another size, the picture is decoded whole
/// and cut.
pub(crate) fn decode_region(
    env: Env<'_>,
    data: &[u8],
    ycbcr: bool,
    shift: u32,
    declared: Option<(u32, u32)>,
    region: Rect,
) -> Result<(Tile, (u32, u32))> {
    let shift = shift.min(3);
    check(env.limits, data, declared)?;
    if let Some(part) = native_region(env, data, ycbcr, shift, declared, region) {
        return Ok(part);
    }
    let t = decode_reduced(env, data, ycbcr, shift, declared)?;
    let full = (t.width, t.height);
    Ok((t.crop(env, region), full))
}

/// [`decode_region`] by the decoder's own region decode, the checks of [`check`] made: `None`
/// when the codestream does not allow it, or when the decode fails or gives another size than
/// the region's. A codestream that failed is remembered ([`REFUSED`]): a part of it again is
/// `None` without a try, as a codestream the decoder refuses would fail each time.
fn native_region(
    env: Env<'_>,
    data: &[u8],
    ycbcr: bool,
    shift: u32,
    declared: Option<(u32, u32)>,
    region: Rect,
) -> Option<(Tile, (u32, u32))> {
    let (full, image) = reduced_size(data, shift)?;
    if shift > 0 && decompositions(data).unwrap_or(0) < shift {
        return None;
    }
    let (x, y, w, h) = clip(region, full.0, full.1);
    if w == 0 || h == 0 {
        return None;
    }
    // the full-resolution pixels of the reduced ones, cut at the image's edge
    let d = 1u64 << shift;
    let span = |at: u32, len: u32, size: u64| {
        let a = u64::from(at) * d;
        let b = (u64::from(at) + u64::from(len)).saturating_mul(d).min(size);
        Some((
            u32::try_from(a).ok()?,
            u32::try_from(b.checked_sub(a)?).ok()?,
        ))
    };
    let ((rx, rw), (ry, rh)) = (span(x, w, image.0)?, span(y, h, image.1)?);
    let part = Region {
        x: rx,
        y: ry,
        width: rw,
        height: rh,
    };
    // a codestream whose region decode failed before is decoded whole at once
    let key = refusal_key(data, shift);
    if REFUSED.with_borrow(|r| r.contains(&key)) {
        return None;
    }
    #[cfg(test)]
    NATIVE_TRIES.set(NATIVE_TRIES.get() + 1);
    #[cfg(test)]
    let failed = FAIL_NATIVE.get();
    #[cfg(not(test))]
    let failed = false;
    let t = rust::decode_part(env, data, ycbcr, shift, declared, Some(part))
        .ok()
        .filter(|t| !failed && (t.width, t.height) == (w, h));
    if t.is_none() {
        REFUSED.with_borrow_mut(|r| {
            if r.len() >= REFUSED_KEYS {
                r.remove(0);
            }
            r.push(key);
        });
    }
    Some((t?, full))
}

/// Codestreams [`REFUSED`] remembers on a thread; past them the oldest is forgotten.
const REFUSED_KEYS: usize = 64;

thread_local! {
    /// The codestreams (their [`refusal_key`]) whose region decode failed on this thread: a part
    /// of one again is decoded whole and cut without trying the region decode first. A
    /// remembered key that another codestream shares only costs that one its region decode.
    static REFUSED: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
thread_local! {
    /// The tests' switch: the decoder's region decode fails, as a bug of it would.
    static FAIL_NATIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Region decodes tried on this thread.
    static NATIVE_TRIES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// What names a codestream (and the reduction) in [`REFUSED`]: its length and its first and
/// last bytes (the main header, the tile header, the end of the data) hashed, not the whole
/// stream.
fn refusal_key(data: &[u8], shift: u32) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    let ends = 256.min(data.len());
    (data.len(), shift).hash(&mut h);
    data[..ends].hash(&mut h);
    data[data.len() - ends..].hash(&mut h);
    h.finish()
}

/// The size at 1/2^`shift` of the image of the SIZ marker (`ceil(x1 / 2^shift) - ceil(x0 /
/// 2^shift)`, likewise high), and its full-resolution size: `None` unless the image starts on a
/// multiple of 2^`shift` and no component is subsampled, or when the marker is cut.
fn reduced_size(data: &[u8], shift: u32) -> Option<((u32, u32), (u64, u64))> {
    let n = usize::try_from(components(data)?).ok()?;
    let siz = codestream(data)?.get(2..2 + 40 + 3 * n)?;
    let u = |i: usize| be_u32(siz, i).map(u64::from);
    let (x1, y1, x0, y0) = (u(6)?, u(10)?, u(14)?, u(18)?);
    let d = 1u64 << shift;
    // Ssiz, XRsiz, YRsiz of each component
    let plain = siz[40..]
        .as_chunks::<3>()
        .0
        .iter()
        .all(|c| c[1] == 1 && c[2] == 1);
    if !plain || x0 % d != 0 || y0 % d != 0 || x1 < x0 || y1 < y0 {
        return None;
    }
    let reduced = |a: u64, b: u64| u32::try_from(b.div_ceil(d) - a / d).ok();
    Some(((reduced(x0, x1)?, reduced(y0, y1)?), (x1 - x0, y1 - y0)))
}

/// `t` box-averaged by 2^`shift`.
fn reduce(t: Tile, shift: u32) -> Tile {
    if shift == 0 {
        t
    } else {
        box_downscale(&t, 1 << shift)
    }
}

/// The checks of the header [`decode`] makes before a decoder allocates.
fn check(limits: &Limits, data: &[u8], declared: Option<(u32, u32)>) -> Result<()> {
    // the size the codestream declares, before a decoder allocates for it
    let (w, h) = size(data).ok_or_else(|| decode_err(CodecName::J2k, "JPEG 2000: no SIZ"))?;
    check_frame(CodecName::J2k, w, h, declared, limits)?;
    // and thousands of components, each a plane of that size
    match components(data) {
        // the decoder holds every component as 4-byte samples: a few hundred bytes may declare 3 planes of 2^27 samples, 1.6 GB before a pixel is read
        Some(n @ 1..=MAX_COMPONENTS)
            if w.saturating_mul(h).saturating_mul(n * 4) > limits.j2k_decoder_bytes.as_bytes() =>
        {
            return Err(decode_err(
                CodecName::J2k,
                format!("JPEG 2000: {w}x{h} x {n} components exceed the decoder budget"),
            ));
        }
        Some(1..=MAX_COMPONENTS) => {}
        n => {
            return Err(decode_err(
                CodecName::J2k,
                format!(
                    "JPEG 2000: {} components",
                    n.map_or("bad".into(), |n| n.to_string())
                ),
            ));
        }
    }
    if has_palette(data) {
        return Err(decode_err(CodecName::J2k, "JPEG 2000: palette (pclr box)"));
    }
    // a few bytes can declare thousands of tiles, each set up by the decoder
    match tiles(data) {
        Some(n) => limits.within(Limit::J2kTiles, n)?,
        None => return Err(decode_err(CodecName::J2k, "JPEG 2000: bad tiles")),
    }
    Ok(())
}

/// Wavelet decomposition levels of the main header: the COD marker's, or fewer in a COC marker
/// (one component's); `None` when the main header cannot be parsed.
fn decompositions(data: &[u8]) -> Option<u32> {
    let cs = codestream(data)?;
    // Csiz from SIZ: Ccoc takes 2 bytes past 256 components
    let wide = components(data)? > 256;
    let mut levels: Option<u32> = None;
    let mut i = 2;
    while i + 4 <= cs.len() {
        if cs[i] != 0xff {
            return None;
        }
        let m = cs[i + 1];
        let len = u16::from_be_bytes([cs[i + 2], cs[i + 3]]) as usize;
        let at = match m {
            // COD: Lcod Scod SGcod(4) SPcod(decompositions, ...)
            0x52 => Some(i + 4 + 1 + 4),
            // COC: Lcoc Ccoc(1 or 2) Scoc SPcoc(decompositions, ...)
            0x53 => Some(i + 4 + if wide { 2 } else { 1 } + 1),
            // SOT, SOD, EOC: the main header ended
            0x90 | 0x93 | 0xd9 => break,
            _ => None,
        };
        if let Some(at) = at {
            let n = u32::from(*cs.get(at)?);
            levels = Some(levels.map_or(n, |l| l.min(n)));
        }
        i += 2 + len;
    }
    levels
}

/// Whether the codestream applies a multiple-component transform (COD marker), `None` when the
/// main header cannot be parsed.
pub(crate) fn codestream_mct(data: &[u8]) -> Option<bool> {
    let cs = codestream(data)?;
    let mut i = 2;
    while i + 4 <= cs.len() {
        if cs[i] != 0xff {
            return None;
        }
        let m = cs[i + 1];
        let len = u16::from_be_bytes([cs[i + 2], cs[i + 3]]) as usize;
        match m {
            // COD: Lcod Scod SGcod(progression, layers(2), MCT)
            0x52 => return cs.get(i + 4 + 4).map(|&v| v != 0),
            0x90 | 0x93 | 0xd9 => return None,
            _ => i += 2 + len,
        }
    }
    None
}

/// Whether `data` is a JP2 file (boxes), not a bare codestream.
fn is_jp2(data: &[u8]) -> bool {
    data.len() >= 12 && data[4..8] == *b"jP  "
}

/// The first box of `rest`: its type, its contents and the bytes after it; `None` for a box
/// that does not fit.
fn next_box(rest: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    // LBox, TBox, then XLBox when LBox is 1; LBox 0: the box runs to the end
    let len = be_u32(rest, 0)?;
    let kind = rest.get(4..8)?;
    // a length past the address space (32-bit targets) does not fit `rest` either
    let (head, len) = match len {
        0 => (8, rest.len()),
        1 => (16, usize::try_from(be_u64(rest, 8)?).ok()?),
        n => (8, usize::try_from(n).ok()?),
    };
    if len < head || len > rest.len() {
        return None;
    }
    Some((kind, &rest[head..len], &rest[len..]))
}

/// The codestream: `data`, or the codestream box of a JP2 file, found by walking the boxes as
/// the decoders do (the bytes `jp2c` may appear earlier, inside another box).
pub(super) fn codestream(data: &[u8]) -> Option<&[u8]> {
    let cs = if is_jp2(data) {
        let mut rest = data;
        loop {
            let (kind, body, after) = next_box(rest)?;
            if kind == b"jp2c" {
                break body;
            }
            rest = after;
        }
    } else {
        data
    };
    (cs.len() >= 4 && cs[..2] == [0xff, 0x4f]).then_some(cs)
}

/// Whether a JP2 file has a palette (`pclr` box, in the JP2 header box): a decoder expands it to
/// one plane per palette column, up to 255 of the image's size, past the components counted
/// against the decoder budget. Slides store RGB or YCbCr components, never a palette.
fn has_palette(data: &[u8]) -> bool {
    if !is_jp2(data) {
        return false;
    }
    let mut rest = data;
    while let Some((kind, body, after)) = next_box(rest) {
        if kind == b"pclr" {
            return true;
        }
        if kind == b"jp2h" {
            let mut sub = body;
            while let Some((kind, _, after)) = next_box(sub) {
                if kind == b"pclr" {
                    return true;
                }
                sub = after;
            }
        }
        if kind == b"jp2c" {
            break;
        }
        rest = after;
    }
    false
}

/// Most components: RGB and alpha. Slides hold 1 or 3.
pub(super) const MAX_COMPONENTS: u64 = 4;

/// The first `len` bytes of the SIZ marker segment (always the first after SOC), as a reader of
/// its 32-bit fields.
fn siz(data: &[u8], len: usize) -> Option<impl Fn(usize) -> Option<u64> + '_> {
    let siz = codestream(data)?.get(2..2 + len)?;
    (siz[..2] == [0xff, 0x51]).then_some(move |i: usize| be_u32(siz, i).map(u64::from))
}

/// Image width and height from the SIZ marker.
pub(crate) fn size(data: &[u8]) -> Option<(u64, u64)> {
    let u = siz(data, 22)?;
    // Xsiz, Ysiz, XOsiz, YOsiz
    Some((u(6)?.saturating_sub(u(14)?), u(10)?.saturating_sub(u(18)?)))
}

/// Number of components (Csiz) from the SIZ marker.
fn components(data: &[u8]) -> Option<u64> {
    let siz = codestream(data)?.get(2..2 + 40)?;
    (siz[..2] == [0xff, 0x51]).then(|| u64::from(u16::from_be_bytes([siz[38], siz[39]])))
}

/// Number of tiles from the SIZ marker; `None` for a zero tile size.
fn tiles(data: &[u8]) -> Option<u64> {
    let u = siz(data, 38)?;
    // Xsiz, Ysiz, XTsiz, YTsiz, XTOsiz, YTOsiz
    let (tw, th) = (u(22)?, u(26)?);
    if tw == 0 || th == 0 {
        return None;
    }
    let across = u(6)?.saturating_sub(u(30)?).div_ceil(tw);
    let down = u(10)?.saturating_sub(u(34)?).div_ceil(th);
    Some(across.saturating_mul(down))
}

/// OpenSlide's YCbCr conversion (same tables as its JPEG 2000 path).
#[cfg(test)]
fn ycbcr_to_rgb([y, cb, cr]: [i32; 3]) -> [i32; 3] {
    let (cb, cr) = (f64::from(cb - 128), f64::from(cr - 128));
    let g = ((65536.0 * (0.5 - 0.34414 * cb)).round() as i64
        + (65536.0 * (-0.71414 * cr)).round() as i64)
        >> 16;
    [
        y + (1.402 * cr).round() as i32,
        y + g as i32,
        y + (1.772 * cb).round() as i32,
    ]
}

#[cfg(test)]
mod tests {
    use crate::{
        codecs::{
            env::{TestEnv, TestTile},
            ycbcr::YcbcrTables,
        },
        core::error::{Error, Limit},
    };

    /// The decoder with the codec tests' arguments, buffers and limits of its own.
    fn decode(data: &[u8], ycbcr: bool, declared: Option<(u32, u32)>) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode(t.env(), data, ycbcr, declared).map(TestTile::from)
    }

    fn decode_reduced(
        data: &[u8],
        ycbcr: bool,
        shift: u32,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode_reduced(t.env(), data, ycbcr, shift, declared).map(TestTile::from)
    }

    fn check(data: &[u8], declared: Option<(u32, u32)>) -> Result<()> {
        super::check(&Limits::DEFAULT, data, declared)
    }

    /// j2k alone, without the checks of `decode`, with the codec tests' arguments.
    mod pure {
        use super::*;

        pub(super) fn decode(
            data: &[u8],
            ycbcr: bool,
            declared: Option<(u32, u32)>,
        ) -> Result<TestTile> {
            let t = TestEnv::new();
            rust::decode(t.env(), data, ycbcr, 0, declared).map(TestTile::from)
        }
    }

    /// Three components each within the pixel cap, whose planes would take 1.6 GB of decoder
    /// memory (the fuzzer's 347 bytes): refused before decoding.
    #[test]
    fn planes_over_the_decoder_budget_are_refused() {
        // the fuzz input's first byte is the target's YCbCr flag: 11033 x 12161, 3 components
        let cs = &include_bytes!("../../../fuzz/regressions/j2k/planes-over-budget")[1..];
        let e = check(cs, None).unwrap_err().to_string();
        assert!(e.contains("decoder budget"), "{e}");
    }

    /// A JP2 file with a palette, whose expansion the decoder budget would not count: refused
    /// before decoding, wherever the box is.
    #[test]
    fn jp2_palettes_are_refused() {
        let bx = |kind: &[u8], body: &[u8]| {
            let mut b = ((8 + body.len()) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(kind);
            b.extend_from_slice(body);
            b
        };
        let mut cs = vec![0xff, 0x4f, 0xff, 0x51, 0, 41, 0, 0];
        for v in [64u32, 64, 0, 0, 64, 64, 0, 0] {
            cs.extend_from_slice(&v.to_be_bytes());
        }
        cs.extend_from_slice(&[0, 1, 7, 1, 1, 0xff, 0xd9]);
        let jp2 = |header: Vec<u8>| {
            let mut f = bx(b"jP  ", &[0x0d, 0x0a, 0x87, 0x0a]);
            f.extend(bx(b"ftyp", b"jp2 \0\0\0\0jp2 "));
            f.extend(header);
            f.extend(bx(b"jp2c", &cs));
            f
        };
        let ihdr = bx(b"ihdr", &[0; 14]);
        // a palette of 255 columns (NE = 1 entry)
        let pclr = bx(b"pclr", &[0, 1, 255]);
        let plain = jp2(bx(b"jp2h", &ihdr));
        assert!(check(&plain, None).is_ok());
        assert!(!has_palette(&cs));
        let with = jp2(bx(b"jp2h", &[ihdr.clone(), pclr.clone()].concat()));
        let e = check(&with, None).unwrap_err().to_string();
        assert!(e.contains("palette"), "{e}");
        assert!(has_palette(&jp2([bx(b"jp2h", &ihdr), pclr].concat())));
    }

    /// A codestream whose SIZ marker declares 60000 x 60000 pixels is refused before a decoder
    /// sees it.
    #[test]
    fn huge_images_are_refused_before_decoding() {
        let mut cs = vec![0xff, 0x4f, 0xff, 0x51, 0, 41, 0, 0];
        for v in [60000u32, 60000, 0, 0, 256, 256, 0, 0] {
            cs.extend_from_slice(&v.to_be_bytes());
        }
        cs.extend_from_slice(&[0, 3, 7, 1, 1, 7, 1, 1, 7, 1, 1, 0xff, 0xd9]);
        let e = decode(&cs, false, None).err().unwrap().to_string();
        assert!(e.contains("60000x60000"), "{e}");
    }

    /// A codestream larger, on either side, than the size its container declares is refused
    /// before decoding by both decoders, whole and reduced, the error naming both sizes; the
    /// declared size or no declared size decodes as before. 32 x 24, by Pillow (OpenJPEG).
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (large inputs)")]
    fn codestreams_larger_than_declared_are_refused() {
        let cs = &include_bytes!("../../../fuzz/seeds/j2k/codestream-rgb")[1..];
        assert_eq!(size(cs), Some((32, 24)));
        type Decoder<'a> = Box<dyn Fn(Option<(u32, u32)>) -> Result<TestTile> + 'a>;
        let decoders: Vec<(&str, Decoder)> = vec![
            ("decode", Box::new(|d| decode(cs, false, d))),
            (
                "decode_reduced",
                Box::new(|d| decode_reduced(cs, false, 2, d)),
            ),
            ("pure", Box::new(|d| pure::decode(cs, false, d))),
            ("pure reduced", Box::new(|d| pure_reduced(cs, d))),
        ];
        for (name, f) in &decoders {
            for (dw, dh) in [(31, 24), (32, 23), (24, 16)] {
                let e = f(Some((dw, dh))).err().unwrap();
                assert!(matches!(e, Error::Corrupt(_)), "{name}: {e:?}");
                assert_eq!(
                    e.to_string(),
                    format!(
                        "corrupt file: JPEG 2000 frame 32x24 larger than the {dw}x{dh} declared"
                    ),
                    "{name}"
                );
            }
            let whole = f(None).unwrap();
            for d in [(32, 24), (33, 24), (512, 512)] {
                let t = f(Some(d)).unwrap();
                assert_eq!((t.width, t.height), (whole.width, whole.height), "{name}");
                assert!(t.data == whole.data, "{name}: pixels differ");
            }
        }
        assert!(check(cs, Some((32, 24))).is_ok());
    }

    /// j2k alone at 1/4, as [`decode_reduced`] runs it.
    fn pure_reduced(cs: &[u8], d: Option<(u32, u32)>) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode_reduced(t.env(), cs, false, 2, d).map(TestTile::from)
    }

    /// A 512 x 512 codestream of 1 x 1 tiles (262,144) is refused before a decoder sees it.
    #[test]
    fn tile_grids_are_bounded() {
        let siz = |t: u32| {
            let mut cs = vec![0xff, 0x4f, 0xff, 0x51, 0, 41, 0, 0];
            for v in [512u32, 512, 0, 0, t, t, 0, 0] {
                cs.extend_from_slice(&v.to_be_bytes());
            }
            cs.extend_from_slice(&[0, 3, 7, 1, 1, 7, 1, 1, 7, 1, 1, 0xff, 0xd9]);
            cs
        };
        assert_eq!(tiles(&siz(512)), Some(1));
        assert_eq!(tiles(&siz(100)), Some(36));
        assert_eq!(tiles(&siz(0)), None);
        for t in [1, 0] {
            let e = decode(&siz(t), false, None).err().unwrap().to_string();
            assert!(e.contains("tiles"), "{e}");
        }
    }

    use super::*;

    /// SOC and a SIZ marker of a `w` x `h` image of `c` components in one tile.
    fn siz(w: u32, h: u32, c: u16) -> Vec<u8> {
        let mut cs = vec![0xff, 0x4f, 0xff, 0x51];
        cs.extend_from_slice(&(38 + 3 * c).to_be_bytes());
        cs.extend_from_slice(&[0, 0]);
        for v in [w, h, 0, 0, w, h, 0, 0] {
            cs.extend_from_slice(&v.to_be_bytes());
        }
        cs.extend_from_slice(&c.to_be_bytes());
        for _ in 0..c {
            cs.extend_from_slice(&[7, 1, 1]);
        }
        cs.extend_from_slice(&[0xff, 0xd9]);
        cs
    }

    /// A JP2 box.
    fn jp2_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    /// The size check reads the codestream box the decoders read, not the first bytes `jp2c`:
    /// a small decoy codestream in an earlier box does not let a huge image through.
    #[test]
    fn jp2_codestream_found_by_its_box() {
        let mut decoy = b"jp2c".to_vec();
        decoy.extend(siz(16, 16, 3));
        let mut f = jp2_box(b"jP  ", &[0x0d, 0x0a, 0x87, 0x0a]);
        f.extend(jp2_box(b"ftyp", b"jp2 \0\0\0\0jp2 "));
        f.extend(jp2_box(b"xml ", &decoy));
        f.extend(jp2_box(b"jp2c", &siz(60000, 60000, 3)));
        assert_eq!(size(&f), Some((60000, 60000)));
        let e = decode(&f, false, None).err().unwrap().to_string();
        assert!(e.contains("60000x60000"), "{e}");
        // a box running past the data: no codestream
        let mut cut = f.clone();
        cut.truncate(f.len() - 10);
        assert_eq!(codestream(&cut), None);
    }

    /// Thousands of components (a plane of the image each) are refused before decoding.
    #[test]
    fn components_are_bounded() {
        assert_eq!(components(&siz(64, 64, 3)), Some(3));
        for c in [0, 5, 16384] {
            let e = decode(&siz(64, 64, c), false, None)
                .err()
                .unwrap()
                .to_string();
            assert!(e.contains(&format!("{c} components")), "{e}");
        }
    }

    /// The wavelet levels a reduced decode may skip: COD's, or a COC's when fewer.
    #[test]
    fn decompositions_of_the_main_header() {
        let header = |markers: &[&[u8]]| {
            let mut cs = siz(64, 64, 3);
            cs.truncate(cs.len() - 2);
            for m in markers {
                cs.extend_from_slice(m);
            }
            cs.extend_from_slice(&[0xff, 0xd9]);
            cs
        };
        // COD: Lcod 12, Scod, SGcod (LRCP, 1 layer, MCT), SPcod (5 levels, 64x64 blocks...)
        let cod: &[u8] = &[0xff, 0x52, 0, 12, 0, 0, 0, 1, 1, 5, 4, 4, 0, 1];
        // COC of component 1: Lcoc 9, Ccoc, Scoc, SPcoc (2 levels...)
        let coc: &[u8] = &[0xff, 0x53, 0, 9, 1, 0, 2, 4, 4, 0, 1];
        assert_eq!(decompositions(&header(&[cod])), Some(5));
        assert_eq!(decompositions(&header(&[cod, coc])), Some(2));
        assert_eq!(decompositions(&header(&[])), None);
        // cut inside the COD marker
        let cut = header(&[cod]);
        assert_eq!(decompositions(&cut[..cut.len() - 8]), None);
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (large inputs)")]
    fn ycbcr_tables_match_the_conversion() {
        let t = &YcbcrTables::openslide();
        for y in [0, 1, 37, 128, 200, 254, 255] {
            for cb in 0..=255u8 {
                for cr in 0..=255u8 {
                    let want = ycbcr_to_rgb([y, i32::from(cb), i32::from(cr)])
                        .map(|v| v.clamp(0, 255) as u8);
                    assert_eq!(t.rgb(y, cb, cr), want, "{y} {cb} {cr}");
                }
            }
        }
    }

    /// SOC and a full SIZ marker: image `x` x `y` from offset `o`, tiles `t` from offset `to`,
    /// `c` components.
    fn siz_full(x: [u32; 2], o: [u32; 2], t: [u32; 2], to: [u32; 2], c: u16) -> Vec<u8> {
        let mut cs = vec![0xff, 0x4f, 0xff, 0x51];
        cs.extend_from_slice(&(38 + 3 * c).to_be_bytes());
        cs.extend_from_slice(&[0, 0]);
        for v in [x[0], x[1], o[0], o[1], t[0], t[1], to[0], to[1]] {
            cs.extend_from_slice(&v.to_be_bytes());
        }
        cs.extend_from_slice(&c.to_be_bytes());
        for _ in 0..c {
            cs.extend_from_slice(&[7, 1, 1]);
        }
        cs
    }

    /// Image size, the offset taken off (none past it), and tiles counted from the tile offset.
    #[rstest::rstest]
    #[case::plain([600, 400], [0, 0], [256, 256], [0, 0], (600, 400), 6)]
    #[case::image_offset([600, 400], [88, 10], [256, 256], [0, 0], (512, 390), 6)]
    #[case::tile_offset([600, 400], [88, 10], [256, 256], [80, 5], (512, 390), 6)]
    #[case::tile_offset_drops_a_column([600, 400], [100, 0], [256, 256], [100, 0], (500, 400), 4)]
    #[case::offset_past_the_image([600, 400], [601, 400], [256, 256], [0, 0], (0, 0), 6)]
    #[case::one_pixel([1, 1], [0, 0], [1, 1], [0, 0], (1, 1), 1)]
    #[case::u32_max([u32::MAX, u32::MAX], [0, 0], [1, 1], [0, 0], (u64::from(u32::MAX), u64::from(u32::MAX)), u64::from(u32::MAX) * u64::from(u32::MAX))]
    #[case::u32_tiles([u32::MAX, u32::MAX], [0, 0], [u32::MAX, u32::MAX], [0, 0], (u64::from(u32::MAX), u64::from(u32::MAX)), 1)]
    fn siz_sizes_and_tiles(
        #[case] x: [u32; 2],
        #[case] o: [u32; 2],
        #[case] t: [u32; 2],
        #[case] to: [u32; 2],
        #[case] want: (u64, u64),
        #[case] want_tiles: u64,
    ) {
        let cs = siz_full(x, o, t, to, 3);
        assert_eq!(size(&cs), Some(want));
        assert_eq!(tiles(&cs), Some(want_tiles));
        assert_eq!(components(&cs), Some(3));
    }

    #[rstest::rstest]
    #[case::tile_width_0([0, 256])]
    #[case::tile_height_0([256, 0])]
    fn zero_sized_tiles_are_none(#[case] t: [u32; 2]) {
        let cs = siz_full([600, 400], [0, 0], t, [0, 0], 3);
        assert_eq!(tiles(&cs), None);
        let e = check(&cs, None).unwrap_err().to_string();
        assert_eq!(e, "JPEG 2000 decode error: JPEG 2000: bad tiles");
    }

    /// Each field needs its bytes: a SIZ cut short gives no size, tiles or components.
    #[rstest::rstest]
    #[case::size(22, None, None, None)]
    #[case::size_and_tiles(38, Some((600, 400)), None, None)]
    #[case::all_but_one_byte(41, Some((600, 400)), Some(6), None)]
    #[case::all(42, Some((600, 400)), Some(6), Some(3))]
    fn short_siz_markers(
        #[case] keep: usize,
        #[case] size_want: Option<(u64, u64)>,
        #[case] tiles_want: Option<u64>,
        #[case] comps_want: Option<u64>,
    ) {
        let cs = &siz_full([600, 400], [0, 0], [256, 256], [0, 0], 3)[..keep];
        assert_eq!(size(cs), size_want);
        assert_eq!(tiles(cs), tiles_want);
        assert_eq!(components(cs), comps_want);
    }

    #[rstest::rstest]
    #[case::empty(&[])]
    #[case::soc_only(&[0xff, 0x4f])]
    #[case::not_soc(&[0xff, 0x4e, 0xff, 0x51, 0, 0])]
    #[case::not_siz(&[0xff, 0x4f, 0xff, 0x52, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])]
    fn no_codestream_no_siz(#[case] b: &[u8]) {
        assert_eq!(size(b), None);
        assert_eq!(components(b), None);
        assert_eq!(
            check(b, None).unwrap_err().to_string(),
            "JPEG 2000 decode error: JPEG 2000: no SIZ"
        );
    }

    /// The decoder budget, 4 bytes a sample of every component: at it accepted, past it refused
    /// (default budget 512 MiB).
    #[rstest::rstest]
    #[case::four_at_the_budget(8192, 4096, 4, None)]
    #[case::four_past_it(
        8193,
        4096,
        4,
        Some("JPEG 2000: 8193x4096 x 4 components exceed the decoder budget")
    )]
    #[case::three_under_it(6688, 6688, 3, None)]
    #[case::three_past_it(
        6689,
        6689,
        3,
        Some("JPEG 2000: 6689x6689 x 3 components exceed the decoder budget")
    )]
    #[case::one_at_the_pixel_cap(16384, 8192, 1, None)]
    #[case::one_past_the_pixel_cap(16385, 8192, 1, Some("16385x8192 pixels, more than 134217728"))]
    fn the_decoder_budget_at_its_edge(
        #[case] w: u32,
        #[case] h: u32,
        #[case] c: u16,
        #[case] want: Option<&str>,
    ) {
        let cs = siz_full([w, h], [0, 0], [w, h], [0, 0], c);
        match (check(&cs, None), want) {
            (Ok(()), None) => {}
            (
                Err(Error::Decode {
                    codec: CodecName::J2k,
                    source,
                    ..
                }),
                Some(w),
            ) => {
                assert_eq!(source.to_string(), w)
            }
            (r, w) => panic!("{r:?}, expected {w:?}"),
        }
    }

    /// The tile cap is `Limits::j2k_tiles`: 4096 by default; past it, `LimitExceeded` naming it.
    #[rstest::rstest]
    #[case::at_the_cap(64, 64, None)]
    #[case::one_past(64, 65, Some(4160))]
    fn tiles_up_to_4096(#[case] across: u32, #[case] down: u32, #[case] refused: Option<u64>) {
        let cs = siz_full([across * 2, down * 2], [0, 0], [2, 2], [0, 0], 3);
        assert_eq!(tiles(&cs), Some(u64::from(across) * u64::from(down)));
        match (check(&cs, None), refused) {
            (Ok(()), None) => {}
            (
                Err(Error::LimitExceeded {
                    limit: Limit::J2kTiles,
                    value,
                    max: 4096,
                }),
                Some(v),
            ) => assert_eq!(value, v),
            (r, w) => panic!("{r:?}, expected {w:?}"),
        }
    }

    #[rstest::rstest]
    #[case::lbox_0_to_the_end(&[0, 0, 0, 0, b'a', b'b', b'c', b'd', 1, 2, 3], Some((&b"abcd"[..], &[1u8, 2, 3][..], &[][..])))]
    #[case::exact(&[0, 0, 0, 10, b'a', b'b', b'c', b'd', 1, 2, 9], Some((&b"abcd"[..], &[1u8, 2][..], &[9u8][..])))]
    #[case::empty_body(&[0, 0, 0, 8, b'a', b'b', b'c', b'd'], Some((&b"abcd"[..], &[][..], &[][..])))]
    #[case::xlbox(&[0, 0, 0, 1, b'x', b'l', b'b', b'x', 0, 0, 0, 0, 0, 0, 0, 17, 5, 6], Some((&b"xlbx"[..], &[5u8][..], &[6u8][..])))]
    #[case::xlbox_under_16(&[0, 0, 0, 1, b'x', b'l', b'b', b'x', 0, 0, 0, 0, 0, 0, 0, 15, 5, 6], None)]
    #[case::xlbox_cut(&[0, 0, 0, 1, b'x', b'l', b'b', b'x', 0, 0, 0], None)]
    #[case::xlbox_u64_max(&[0, 0, 0, 1, b'x', b'l', b'b', b'x', 255, 255, 255, 255, 255, 255, 255, 255], None)]
    #[case::lbox_under_8(&[0, 0, 0, 7, b'a', b'b', b'c', b'd'], None)]
    #[case::lbox_past_the_data(&[0, 0, 0, 9, b'a', b'b', b'c', b'd'], None)]
    #[case::no_type(&[0, 0, 0, 8, b'a', b'b'], None)]
    #[case::no_length(&[0, 0, 0], None)]
    fn jp2_boxes(#[case] b: &[u8], #[case] want: Option<(&[u8], &[u8], &[u8])>) {
        assert_eq!(next_box(b), want);
    }

    /// COD's multiple-component transform flag, `None` without a COD in the main header.
    #[rstest::rstest]
    #[case::mct(&[0xff, 0x52, 0, 12, 0, 0, 0, 1, 1, 5, 4, 4, 0, 1], Some(true))]
    #[case::no_mct(&[0xff, 0x52, 0, 12, 0, 0, 0, 1, 0, 5, 4, 4, 0, 1], Some(false))]
    #[case::mct_2(&[0xff, 0x52, 0, 12, 0, 0, 0, 1, 2, 5, 4, 4, 0, 1], Some(true))]
    #[case::after_qcd(&[0xff, 0x5c, 0, 4, 0, 0, 0xff, 0x52, 0, 12, 0, 0, 0, 1, 1, 5, 4, 4, 0, 1], Some(true))]
    #[case::cod_cut_before_mct(&[0xff, 0x52, 0, 12, 0, 0, 0, 1], None)]
    #[case::tile_part_first(&[0xff, 0x90, 0, 10, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0x52, 0, 12, 0, 0, 0, 1, 1, 5, 4, 4, 0, 1], None)]
    #[case::not_a_marker(&[0x12, 0x52, 0, 12], None)]
    #[case::none(&[], None)]
    fn mct_of_the_main_header(#[case] markers: &[u8], #[case] want: Option<bool>) {
        let mut cs = siz_full([64, 64], [0, 0], [64, 64], [0, 0], 3);
        cs.extend_from_slice(markers);
        assert_eq!(codestream_mct(&cs), want);
    }

    /// Past 256 components, Ccoc takes two bytes: the COC's levels are read after them.
    #[rstest::rstest]
    #[case::one_byte_ccoc(3, &[0xff, 0x53, 0, 9, 1, 0, 2, 4, 4, 0, 1], Some(2))]
    #[case::at_256(256, &[0xff, 0x53, 0, 9, 1, 0, 2, 4, 4, 0, 1], Some(2))]
    #[case::two_byte_ccoc(257, &[0xff, 0x53, 0, 10, 0, 1, 0, 3, 4, 4, 0, 1], Some(3))]
    #[case::coc_more_than_cod(3, &[0xff, 0x53, 0, 9, 1, 0, 7, 4, 4, 0, 1], Some(5))]
    #[case::coc_zero(3, &[0xff, 0x53, 0, 9, 1, 0, 0, 4, 4, 0, 1], Some(0))]
    fn decompositions_with_coc(#[case] c: u16, #[case] coc: &[u8], #[case] want: Option<u32>) {
        let mut cs = siz_full([64, 64], [0, 0], [64, 64], [0, 0], c);
        cs.extend_from_slice(&[0xff, 0x52, 0, 12, 0, 0, 0, 1, 1, 5, 4, 4, 0, 1]);
        cs.extend_from_slice(coc);
        cs.extend_from_slice(&[0xff, 0x90, 0, 10]);
        assert_eq!(decompositions(&cs), want);
    }

    #[rstest::rstest]
    #[case::eleven_bytes(b"\0\0\0\x0cjP  \r\n\x87", false)]
    #[case::twelve(b"\0\0\0\x0cjP  \r\n\x87\n", true)]
    #[case::other_box(b"\0\0\0\x0cjP2 \r\n\x87\n", false)]
    #[case::codestream(&[0xff, 0x4f, 0xff, 0x51, 0, 0, 0, 0, 0, 0, 0, 0], false)]
    fn jp2_signature(#[case] b: &[u8], #[case] want: bool) {
        assert_eq!(is_jp2(b), want);
    }

    /// YCbCr deltas against OpenSlide's float conversion at the extremes.
    #[rstest::rstest]
    #[case::neutral(128, 128, 128, [128, 128, 128])]
    #[case::y_0(0, 128, 128, [0, 0, 0])]
    #[case::y_255(255, 128, 128, [255, 255, 255])]
    #[case::cb_0_cr_0(128, 0, 0, [0, 255, 0])]
    #[case::cb_255_cr_255(128, 255, 255, [255, 0, 255])]
    #[case::red(76, 85, 255, [254, 0, 0])]
    fn ycbcr_points(#[case] y: i32, #[case] cb: u8, #[case] cr: u8, #[case] want: [u8; 3]) {
        assert_eq!(YcbcrTables::openslide().rgb(y, cb, cr), want);
        assert_eq!(
            ycbcr_to_rgb([y, i32::from(cb), i32::from(cr)]).map(|v| v.clamp(0, 255) as u8),
            want
        );
    }

    /// A marker segment: `FF m`, its length, `body`.
    fn seg(m: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![0xff, m];
        v.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        v.extend_from_slice(body);
        v
    }

    /// A COD (`m` 0x52) or COC body: `levels` decomposition levels, code-blocks of 2^`xcb` x
    /// 2^`ycb`, the default precincts.
    fn coding(levels: u8, xcb: u8, ycb: u8) -> Vec<u8> {
        vec![levels, xcb - 2, ycb - 2, 0, 1]
    }

    /// A codestream of `w` x `h` pixels, `n` 8-bit components, one tile, packets empty: SIZ,
    /// COD, QCD, then `tile_part` markers between SOT and SOD (the upstream issue's generator).
    fn coded(w: u32, h: u32, n: u16, cod: &[u8], tile_part: &[u8]) -> Vec<u8> {
        let mut siz = vec![0, 0];
        for v in [w, h, 0, 0, w, h, 0, 0] {
            siz.extend_from_slice(&v.to_be_bytes());
        }
        siz.extend_from_slice(&n.to_be_bytes());
        for _ in 0..n {
            siz.extend_from_slice(&[7, 1, 1]);
        }
        // Scod 0, LRCP, 1 layer, no MCT
        let cod = seg(0x52, &[&[0, 0, 0, 1, 0], cod].concat());
        let qcd = seg(0x5c, &[&[0x40][..], &[8 << 3; 97]].concat());
        let body = [0u8];
        let psot = (12 + tile_part.len() + 2 + body.len()) as u32;
        let sot = seg(0x90, &[&[0, 0][..], &psot.to_be_bytes(), &[0, 1]].concat());
        [
            &[0xff, 0x4f][..],
            &seg(0x51, &siz),
            &cod,
            &qcd,
            &sot,
            tile_part,
            &[0xff, 0x93],
            &body,
            &[0xff, 0xd9],
        ]
        .concat()
    }

    /// Fuzz inputs (target `j2k`): 1 x 11877 pixels whose sub-bands' code-block
    /// grids are 1 x 1485 (or empty). j2k's tag trees grow linearly with the grid: the image is
    /// decoded or refused at once. The same image in 1 x 64 pixels decodes.
    #[test]
    #[cfg_attr(miri, ignore = "a time bound: Miri runs ~100x slower")]
    fn thin_images_take_no_time_in_the_pure_decoder() {
        let thin = &include_bytes!("../../../fuzz/regressions/j2k/pure-tag-trees-thin-image")[1..];
        assert!(check(thin, None).is_ok());
        for cs in [thin.to_vec(), coded(1, 32768, 1, &coding(1, 6, 2), &[])] {
            let t = std::time::Instant::now();
            let _ = pure::decode(&cs, false, None);
            assert!(
                t.elapsed() < std::time::Duration::from_secs(1),
                "decoded or refused at once"
            );
        }
        let small = coded(1, 64, 1, &coding(1, 6, 2), &[]);
        assert!(pure::decode(&small, false, None).is_ok());
        // 1 x 32768 pixels decode in milliseconds: not refused for it
        assert!(check(&coded(1, 32768, 1, &coding(1, 6, 2), &[]), None).is_ok());
    }

    /// Fuzz input (target `j2k`): code-blocks 2^11 samples wide. Out of the standard (at most
    /// 2^10 a side, 2^12 samples), in the main or a tile-part header, COD or COC: lamelle-j2k
    /// refuses them in its marker parser, before it allocates for the image. The largest
    /// code-blocks of the standard, and 4 x 4 ones, are not refused for their size.
    #[rstest::rstest]
    #[case::cod_width(coded(64, 64, 1, &coding(1, 11, 2), &[]), false)]
    #[case::cod_height(coded(64, 64, 1, &coding(1, 2, 11), &[]), false)]
    #[case::cod_area(coded(64, 64, 1, &coding(1, 7, 6), &[]), false)]
    #[case::tile_part_cod(coded(64, 64, 1, &coding(1, 6, 6), &seg(0x52, &[&[0, 0, 0, 1, 0], &coding(1, 10, 4)[..]].concat())), false)]
    #[case::tile_part_coc(coded(64, 64, 2, &coding(1, 6, 6), &seg(0x53, &[&[1, 0], &coding(0, 3, 11)[..]].concat())), false)]
    #[case::wide(coded(64, 64, 1, &coding(1, 10, 2), &[]), true)]
    #[case::square(coded(64, 64, 1, &coding(1, 6, 6), &[]), true)]
    #[case::tall(coded(64, 64, 1, &coding(1, 2, 10), &[]), true)]
    #[case::smallest(coded(64, 64, 1, &coding(1, 2, 2), &[]), true)]
    fn code_blocks_out_of_the_standard_are_refused(#[case] cs: Vec<u8>, #[case] in_spec: bool) {
        // the size is no reason to refuse: `check` takes every one, the decoder the standard's
        assert!(check(&cs, None).is_ok());
        let parsed = lamelle_j2k::Decoder::new().output_size(&cs, 0, None);
        assert_eq!(parsed.is_ok(), in_spec, "{parsed:?}");
        let fuzz = &include_bytes!("../../../fuzz/regressions/j2k/pure-code-blocks-2-11")[1..];
        assert!(decode(fuzz, false, None).is_err());
    }

    /// A tile grid past `Limits::j2k_tiles` is refused by [`check`]; at the cap it passes; with
    /// the limit raised, 4097 tiles pass, and the ceiling (65536) is the most `Limits::check`
    /// takes. 1 x 1 tiles of a `w` x 1 image (XTsiz and YTsiz set to 1).
    #[rstest::rstest]
    #[case::at_the_cap(4096, 4096, true)]
    #[case::one_past(4097, 4096, false)]
    #[case::raised(4097, 8192, true)]
    #[case::raised_one_past(8193, 8192, false)]
    #[case::at_the_ceiling(65536, 65536, true)]
    fn tile_grids_past_the_cap_are_refused(#[case] w: u32, #[case] cap: u64, #[case] ok: bool) {
        let mut cs = coded(w, 1, 1, &coding(0, 6, 6), &[]);
        // SOC, SIZ marker and length, Rsiz, Xsiz, Ysiz, XOsiz, YOsiz: XTsiz and YTsiz
        cs[24..32].copy_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1]);
        assert_eq!(tiles(&cs), Some(u64::from(w)));
        let limits = Limits {
            j2k_tiles: cap,
            ..Limits::DEFAULT
        };
        assert!(limits.check().is_ok());
        match super::check(&limits, &cs, None) {
            Ok(()) => assert!(ok),
            Err(Error::LimitExceeded {
                limit: Limit::J2kTiles,
                value,
                max,
            }) => assert!(!ok && value == u64::from(w) && max == cap),
            Err(e) => panic!("{e:?}"),
        }
    }

    /// Past the ceiling, 65536 tiles, `Limits::check` refuses the setting by name.
    #[test]
    fn the_tile_cap_has_a_ceiling() {
        let l = Limits {
            j2k_tiles: 65537,
            ..Limits::DEFAULT
        };
        let e = l.check().unwrap_err().to_string();
        assert!(e.contains("limits.j2k_tiles"), "{e}");
    }

    /// An image of no pixel (the image offset at the image's edge, XOsiz = Xsiz or YOsiz =
    /// Ysiz, with a tile reaching past it) passes [`check`] and is refused by both decoders,
    /// whole and reduced: no decoder returns an empty frame (`set.rs`, `fits`, relies on it
    /// for [`FrameRule::AtMost`](crate::core::source::FrameRule::AtMost)).
    #[rstest::rstest]
    #[case::width_0(16, (0, 4))]
    #[case::height_0(20, (64, 0))]
    fn images_of_no_pixel_are_refused(#[case] offset_at: usize, #[case] want: (u64, u64)) {
        let mut cs = coded(64, 4, 3, &coding(0, 6, 6), &[]);
        let edge = if offset_at == 16 { 64u32 } else { 4 };
        // XOsiz or YOsiz at the edge, XTsiz or YTsiz past it
        cs[offset_at..offset_at + 4].copy_from_slice(&edge.to_be_bytes());
        cs[offset_at + 8..offset_at + 12].copy_from_slice(&(2 * edge).to_be_bytes());
        assert_eq!((size(&cs), tiles(&cs)), (Some(want), Some(1)));
        assert!(check(&cs, Some((64, 4))).is_ok());
        assert!(pure::decode(&cs, false, Some((64, 4))).is_err());
        for r in [
            decode(&cs, false, Some((64, 4))),
            decode_reduced(&cs, false, 1, Some((64, 4))),
        ] {
            let e = r.err().unwrap();
            assert!(
                matches!(
                    e,
                    Error::Decode {
                        codec: CodecName::J2k,
                        ..
                    }
                ),
                "{e:?}"
            );
        }
    }

    /// A tile grid whose first tile ends before the image starts (the fuzzer's: XOsiz 43,
    /// XTOsiz 0, XTsiz 16; B.3 forbids it) has tiles outside the image: its headers are
    /// unreadable, refused before decoding.
    #[test]
    fn tiles_outside_the_image_are_refused() {
        let cs = &include_bytes!("../../../fuzz/regressions/j2k/pure-tile-before-image")[1..];
        assert!(decode(cs, false, None).is_err());
    }

    /// The codestreams of the test kit's golden corpus (64 x 64 tiles: Aperio 33003, YCbCr
    /// 9/7, and 33005, RGB 5/3) and the fuzz seeds (32 x 24 RGB and YCbCr, tiled, JP2), each
    /// with whether its samples are YCbCr.
    fn region_codestreams() -> Vec<(String, Vec<u8>, bool)> {
        fn records(b: &[u8]) -> Vec<Vec<u8>> {
            let mut out = Vec::new();
            let mut at = 0;
            while at + 4 <= b.len() {
                let n = u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
                out.push(b[at + 4..at + 4 + n].to_vec());
                at += 4 + n;
            }
            out
        }
        let mut out = Vec::new();
        for (name, b, ycbcr) in [
            (
                "j2k-ycc",
                &include_bytes!("../../../../lamelle-testkit/data/codec/j2k-ycc.bin")[..],
                true,
            ),
            (
                "j2k-rgb",
                &include_bytes!("../../../../lamelle-testkit/data/codec/j2k-rgb.bin")[..],
                false,
            ),
        ] {
            for (i, r) in records(b).into_iter().enumerate() {
                out.push((format!("{name} {i}"), r, ycbcr));
            }
        }
        for (name, b) in [
            (
                "codestream-rgb",
                &include_bytes!("../../../fuzz/seeds/j2k/codestream-rgb")[..],
            ),
            (
                "codestream-ycc",
                &include_bytes!("../../../fuzz/seeds/j2k/codestream-ycc")[..],
            ),
            (
                "tiled",
                &include_bytes!("../../../fuzz/seeds/j2k/tiled")[..],
            ),
            ("jp2", &include_bytes!("../../../fuzz/seeds/j2k/jp2")[..]),
        ] {
            // the first byte is the fuzz target's mode
            out.push((name.to_string(), b[1..].to_vec(), b[0] & 1 == 1));
        }
        out
    }

    /// Regions of a `w` x `h` picture: the whole, odd corners, single rows and columns, the
    /// last pixel, regions over the right and bottom edges, one past the picture, one from
    /// left of and above it.
    fn regions_of(w: u32, h: u32) -> Vec<Rect> {
        let (wi, hi) = (i64::from(w), i64::from(h));
        let mut v = vec![
            Rect::new(0, 0, w, h),
            Rect::new(1, 1, 3, 5),
            Rect::new(3, 5, 7, 9),
            Rect::new(wi / 2 + 1, hi / 3, w / 3 + 1, h / 2 + 1),
            Rect::new(wi - 1, hi - 1, 1, 1),
            Rect::new(wi - 5, 3, 10, 4),
            Rect::new(5, hi - 3, 6, 9),
            Rect::new(wi / 2, hi / 2, w, h),
            Rect::new(3, 0, 1, h),
            Rect::new(0, 7, w, 1),
            Rect::new(-3, -2, 9, 7),
            Rect::new(wi, 0, 4, 4),
        ];
        let mut rng = crate::core::test_rng::Rng::new(u64::from(w) << 32 | u64::from(h));
        for _ in 0..8 {
            let (x, y) = (rng.below(u64::from(w)), rng.below(u64::from(h)));
            let rw = 1 + rng.below(u64::from(w) - x) as u32;
            let rh = 1 + rng.below(u64::from(h) - y) as u32;
            v.push(Rect::new(x as i64, y as i64, rw, rh));
        }
        v
    }

    /// The whole picture cut to `r`, as [`clip`] cuts it.
    fn cut(t: &TestTile, r: Rect) -> (u32, u32, Vec<u8>) {
        let (x, y, w, h) = clip(r, t.width, t.height);
        let mut px = Vec::new();
        for row in y..y + h {
            let at = (row * t.width + x) as usize * 3;
            px.extend_from_slice(&t.data[at..at + w as usize * 3]);
        }
        (w, h, px)
    }

    /// A region of the picture, at every reduction, is the whole decode at that reduction cut
    /// to it, pixel for pixel: corners at odd places, edges, regions over the edge and past
    /// it; and the whole picture's size comes with it. The native region decode runs for the
    /// 64 x 64 codestreams at every reduction (5 wavelet levels, the image at the origin), the
    /// cut of the whole decode where the codestream has fewer levels than the reduction.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (many decodes)")]
    fn regions_are_the_whole_decode_cut() {
        let t = TestEnv::new();
        let mut native = 0;
        for (name, cs, ycbcr) in region_codestreams() {
            for shift in 0..=3u32 {
                let whole = decode_reduced(&cs, ycbcr, shift, None).unwrap();
                let levels = decompositions(&cs).unwrap_or(0);
                let eligible =
                    reduced_size(&cs, shift).is_some() && (shift == 0 || levels >= shift);
                native += usize::from(eligible);
                for r in regions_of(whole.width, whole.height) {
                    // the decoder's own region decode, wherever it is allowed and the region
                    // holds a pixel
                    let (_, _, w, h) = clip(r, whole.width, whole.height);
                    let own = native_region(t.env(), &cs, ycbcr, shift, None, r);
                    assert_eq!(
                        own.is_some(),
                        eligible && w > 0 && h > 0,
                        "{name} 1/2^{shift} {r:?}"
                    );
                    let (part, full) = decode_region(t.env(), &cs, ycbcr, shift, None, r).unwrap();
                    assert_eq!(
                        full,
                        (whole.width, whole.height),
                        "{name} 1/2^{shift} {r:?}"
                    );
                    let (w, h, px) = cut(&whole, r);
                    assert_eq!(
                        (part.width, part.height),
                        (w, h),
                        "{name} 1/2^{shift} {r:?}"
                    );
                    assert!(
                        part.data[..] == px[..],
                        "{name} 1/2^{shift} {r:?}: pixels differ"
                    );
                }
            }
        }
        // every 64 x 64 codestream at every reduction, and the seeds at some
        assert!(native >= 2 * 6 * 4, "{native}");
    }

    /// A region is in the pixels of the picture at the reduction: the full-resolution pixels
    /// of the reduced ones, cut at the image's edge, and the reduced size of an image that
    /// starts past the origin; no region decode for an image starting off a multiple of the
    /// reduction or of subsampled components.
    #[rstest::rstest]
    #[case::origin([64, 48], [0, 0], 1, Some(((32, 24), (64, 48))))]
    #[case::odd_size([33, 23], [0, 0], 2, Some(((9, 6), (33, 23))))]
    #[case::offset_on_the_grid([72, 52], [8, 4], 2, Some(((16, 12), (64, 48))))]
    #[case::offset_off_the_grid([72, 52], [6, 4], 2, None)]
    #[case::full_resolution([72, 52], [7, 3], 0, Some(((65, 49), (65, 49))))]
    fn reduced_sizes(
        #[case] x: [u32; 2],
        #[case] o: [u32; 2],
        #[case] shift: u32,
        #[case] want: Option<((u32, u32), (u64, u64))>,
    ) {
        let cs = siz_full(x, o, [x[0], x[1]], [0, 0], 3);
        assert_eq!(reduced_size(&cs, shift), want);
    }

    #[test]
    fn subsampled_components_take_no_region_decode() {
        let mut cs = siz_full([64, 64], [0, 0], [64, 64], [0, 0], 3);
        assert!(reduced_size(&cs, 1).is_some());
        // XRsiz of the second component
        cs[2 + 40 + 3 + 1] = 2;
        assert_eq!(reduced_size(&cs, 1), None);
    }

    /// The golden 64 x 64 codestreams moved to image and tile origin (64, 64): XOsiz, YOsiz,
    /// XTOsiz and YTOsiz are no longer 0, every partition and wavelet parity is the same, so
    /// are the pixels. A region of them, at every reduction, is decoded by the decoder's own
    /// region decode and is the whole decode cut to it.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (many decodes)")]
    fn regions_of_an_image_off_the_origin_are_the_whole_decode_cut() {
        let t = TestEnv::new();
        let mut native = 0;
        for (name, cs0, ycbcr) in region_codestreams() {
            if !name.starts_with("j2k-") {
                continue;
            }
            let mut cs = cs0.clone();
            assert_eq!(&cs[0..4], &[0xff, 0x4f, 0xff, 0x51]);
            // SIZ: Xsiz, Ysiz at 8, XOsiz, YOsiz at 16, XTsiz, YTsiz at 24, XTOsiz, YTOsiz at 32
            let rd = |c: &[u8], i: usize| u32::from_be_bytes(c[i..i + 4].try_into().unwrap());
            let wr =
                |c: &mut Vec<u8>, i: usize, v: u32| c[i..i + 4].copy_from_slice(&v.to_be_bytes());
            let (xs, ys) = (rd(&cs, 8), rd(&cs, 12));
            assert_eq!(
                (rd(&cs, 16), rd(&cs, 20), rd(&cs, 32), rd(&cs, 36)),
                (0, 0, 0, 0)
            );
            assert!(rd(&cs, 24) >= xs && rd(&cs, 28) >= ys, "{name}: one tile");
            wr(&mut cs, 8, xs + 64);
            wr(&mut cs, 12, ys + 64);
            for i in [16, 20, 32, 36] {
                wr(&mut cs, i, 64);
            }
            for shift in 0..=3u32 {
                let base = decode_reduced(&cs0, ycbcr, shift, None).unwrap();
                let whole = decode_reduced(&cs, ycbcr, shift, None).unwrap();
                assert_eq!(
                    (whole.width, whole.height),
                    (base.width, base.height),
                    "{name}"
                );
                assert!(
                    whole.data == base.data,
                    "{name} 1/2^{shift}: the origin changed pixels"
                );
                for r in regions_of(whole.width, whole.height) {
                    let (_, _, w, h) = clip(r, whole.width, whole.height);
                    let own = native_region(t.env(), &cs, ycbcr, shift, None, r);
                    assert_eq!(own.is_some(), w > 0 && h > 0, "{name} 1/2^{shift} {r:?}");
                    native += usize::from(own.is_some());
                    let (part, full) = decode_region(t.env(), &cs, ycbcr, shift, None, r).unwrap();
                    assert_eq!(full, (whole.width, whole.height));
                    let (w, h, px) = cut(&whole, r);
                    assert_eq!(
                        (part.width, part.height),
                        (w, h),
                        "{name} 1/2^{shift} {r:?}"
                    );
                    assert!(
                        part.data[..] == px[..],
                        "{name} 1/2^{shift} {r:?}: pixels differ"
                    );
                }
            }
        }
        assert!(native > 100, "{native}");
    }

    /// A codestream whose region decode failed is decoded whole and cut, the same pixels, and
    /// the region decode is not tried for it again; another codestream still tries it.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (many decodes)")]
    fn a_failed_region_decode_is_not_tried_again() {
        let t = TestEnv::new();
        let streams = region_codestreams();
        let (_, cs, ycbcr) = &streams[0];
        let (_, other, other_ycbcr) = &streams[1];
        let whole = decode_reduced(cs, *ycbcr, 1, None).unwrap();
        let r = Rect::new(3, 5, 7, 9);
        let (w, h, px) = cut(&whole, r);
        let tries = || NATIVE_TRIES.get();
        let before = tries();
        FAIL_NATIVE.set(true);
        let (part, _) = decode_region(t.env(), cs, *ycbcr, 1, None, r).unwrap();
        FAIL_NATIVE.set(false);
        assert_eq!(tries(), before + 1);
        assert_eq!((part.width, part.height), (w, h));
        assert!(part.data[..] == px[..], "pixels differ");
        // the same codestream: not tried, decoded whole and cut
        assert!(native_region(t.env(), cs, *ycbcr, 1, None, r).is_none());
        let (part, _) = decode_region(t.env(), cs, *ycbcr, 1, None, r).unwrap();
        assert_eq!(tries(), before + 1);
        assert!(part.data[..] == px[..], "pixels differ");
        // at another reduction, or another codestream: tried
        assert!(native_region(t.env(), cs, *ycbcr, 0, None, r).is_some());
        assert!(native_region(t.env(), other, *other_ycbcr, 1, None, r).is_some());
        assert_eq!(tries(), before + 3);
    }
}
