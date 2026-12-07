//! JPEG tiles: abbreviated streams (TIFF JPEGTables), streams coded in RGB, decode into the tile
//! buffer that the cache keeps. The back-end is the codec set's: libjpeg-turbo when it asked
//! for it, zune-jpeg otherwise.

use std::cell::RefCell;

use crate::core::{
    error::{CodecName, Error, Result, decode_err},
    pixel::box_downscale_rgb8,
    source::JpegColor as Coding,
};

#[cfg(feature = "turbojpeg")]
use super::turbo;
use super::{
    super::env::{Env, Tile},
    header::parse_header,
    zune::decode_stream_zune,
};

/// Adobe APP14 segment with transform 0: tells the decoder the components are not YCbCr.
const ADOBE_RGB: [u8; 16] = [
    0xff, 0xee, 0x00, 0x0e, b'A', b'd', b'o', b'b', b'e', 0x00, 0x64, 0, 0, 0, 0, 0,
];
/// The same with transform 1: YCbCr.
const ADOBE_YCBCR: [u8; 16] = [
    0xff, 0xee, 0x00, 0x0e, b'A', b'd', b'o', b'b', b'e', 0x00, 0x64, 0, 0, 0, 0, 1,
];

thread_local! {
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Builds one complete stream from optional shared tables and a tile stream, then decodes it.
/// `declared`: the frame size the container gives the stream (a TIFF tile, a DICOM frame), if
/// any; a frame header declaring more is refused before decoding ([`check_frame`]).
pub(crate) fn decode(
    env: Env<'_>,
    data: &[u8],
    tables: Option<&[u8]>,
    coding: Coding,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    if tables.is_none() && coding == Coding::Auto {
        return decode_stream(env, data, declared);
    }
    with_stream(data, tables, coding, |s| decode_stream(env, s, declared))
}

/// [`decode`] at 1/2^`shift` scale (`shift` 0 to 3): libjpeg-turbo's DCT scaling, which skips
/// most of the inverse DCT; sizes round up like libjpeg's. A stream libjpeg-turbo will not
/// scale (lossless) is decoded whole and box-averaged, as zune-jpeg's are.
/// `declared` is the full-resolution frame size, as for [`decode`].
pub(crate) fn decode_reduced(
    env: Env<'_>,
    data: &[u8],
    tables: Option<&[u8]>,
    coding: Coding,
    shift: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    let denom = 1u32 << shift.min(3);
    let scaled = |s: &[u8]| decode_scaled(env, s, denom, declared);
    let t = if tables.is_none() && coding == Coding::Auto {
        scaled(data)
    } else {
        with_stream(data, tables, coding, scaled)
    };
    match t {
        Ok(t) => Ok(t),
        // a frame larger than declared is refused at any scale
        Err(e @ Error::Corrupt(_)) => Err(e),
        Err(_) if denom > 1 => Ok(box_downscale(
            &decode(env, data, tables, coding, declared)?,
            denom,
        )),
        Err(e) => Err(e),
    }
}

/// Runs `f` on one complete stream: SOI, the colour marker of `coding`, the tables, the tile
/// stream.
fn with_stream(
    data: &[u8],
    tables: Option<&[u8]>,
    coding: Coding,
    f: impl FnOnce(&[u8]) -> Result<Tile>,
) -> Result<Tile> {
    SCRATCH.with_borrow_mut(|buf| {
        buf.clear();
        buf.extend_from_slice(&[0xff, 0xd8]);
        match coding {
            Coding::Rgb => buf.extend_from_slice(&ADOBE_RGB),
            Coding::YCbCr => buf.extend_from_slice(&ADOBE_YCBCR),
            Coding::Auto => {}
        }
        if let Some(t) = tables {
            // tables-only stream: SOI tables EOI
            let t = t.strip_prefix(&[0xff, 0xd8]).unwrap_or(t);
            let t = t.strip_suffix(&[0xff, 0xd9]).unwrap_or(t);
            buf.extend_from_slice(t);
        }
        buf.extend_from_slice(data.strip_prefix(&[0xff, 0xd8]).unwrap_or(data));
        f(buf)
    })
}

/// Decodes a stream of any precision (2 to 16 bits: JPEG Lossless, 12-bit JPEG Extended) into
/// 8-bit RGB: a sample `v` of a stream with more than 8 bits becomes `v >> (bits - 8)` (at most
/// 255), `bits` being the smaller of `stored` and the stream precision. 8-bit DCT streams take
/// the usual path; the others need libjpeg-turbo (zune-jpeg reads 8-bit DCT streams only).
/// `declared` as for [`decode`].
pub(crate) fn decode_deep(
    env: Env<'_>,
    data: &[u8],
    coding: Coding,
    stored: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    with_stream(data, None, coding, |s| {
        decode_deep_stream(env, s, stored, declared)
    })
}

fn decode_deep_stream(
    env: Env<'_>,
    s: &[u8],
    stored: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    let h = parse_header(s)?.ok_or_else(|| decode_err(CodecName::Jpeg, "JPEG: no scan"))?;
    let (marker, precision) = (s[h.sof + 1], s[h.sof + 4]);
    if matches!(marker, 0xc0..=0xc2) && precision == 8 {
        return decode_stream(env, s, declared);
    }
    #[cfg(feature = "turbojpeg")]
    if env.turbo {
        return turbo::decode_deep(env, s, stored, declared);
    }
    let _ = (stored, declared);
    Err(no_deep_decoder())
}

/// The codec has no container to name in an `Error::Unsupported`: a decode error that says so.
fn no_deep_decoder() -> Error {
    decode_err(
        CodecName::Jpeg,
        "unsupported: lossless or 12-bit stream without libjpeg-turbo (zune-jpeg reads 8-bit \
         DCT streams only)",
    )
}

/// A complete stream; `declared` as for [`decode`].
pub(crate) fn decode_stream(
    env: Env<'_>,
    stream: &[u8],
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    decode_scaled(env, stream, 1, declared)
}

/// Decodes at 1/`denom` scale (1, 2, 4 or 8); output sizes round up like libjpeg's. `declared`
/// is the full-resolution frame size, as for [`decode`].
pub(crate) fn decode_scaled(
    env: Env<'_>,
    stream: &[u8],
    denom: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    #[cfg(feature = "turbojpeg")]
    if env.turbo {
        return turbo::decode_scaled(env, stream, denom, declared);
    }
    decode_scaled_zune(env, stream, denom, declared)
}

/// zune-jpeg has no DCT scaling: full decode, then box average.
fn decode_scaled_zune(
    env: Env<'_>,
    stream: &[u8],
    denom: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    let t = decode_stream_zune(env, stream, declared)?;
    Ok(if denom == 1 {
        t
    } else {
        box_downscale(&t, denom)
    })
}

/// The tile shrunk by `d` on each side, each pixel its box's mean ([`box_downscale_rgb8`]).
pub(crate) fn box_downscale(t: &Tile, d: u32) -> Tile {
    // a tile holds its pixels (`Tile::new`); a mismatch gives an empty tile, which the
    // decoded-size check then refuses
    match box_downscale_rgb8(t.width, t.height, &t.data, d) {
        Some((w, h, data)) => Tile::vec(w, h, data),
        None => Tile::vec(0, 0, Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::env::TestTile;

    /// The box average, its pixels in a plain vector.
    fn box_downscale(t: &Tile, d: u32) -> TestTile {
        super::box_downscale(t, d).into()
    }

    fn tile(w: u32, h: u32, f: impl Fn(u32, u32, usize) -> u8) -> Tile {
        let mut d = Vec::new();
        for y in 0..h {
            for x in 0..w {
                for c in 0..3 {
                    d.push(f(x, y, c));
                }
            }
        }
        Tile::vec(w, h, d)
    }

    /// Box averages, rounded half up, the edge boxes over the pixels they hold.
    #[rstest::rstest]
    #[case::identity(3, 2, 1, 3, 2)]
    #[case::halves(4, 2, 2, 2, 1)]
    #[case::odd(5, 3, 2, 3, 2)]
    #[case::eighth(3, 3, 8, 1, 1)]
    #[case::wide(17, 1, 4, 5, 1)]
    #[case::empty(0, 3, 2, 0, 2)]
    fn box_downscale_averages_what_each_box_holds(
        #[case] w: u32,
        #[case] h: u32,
        #[case] d: u32,
        #[case] ow: u32,
        #[case] oh: u32,
    ) {
        let px = |x: u32, y: u32, c: usize| ((x * 37 + y * 101 + c as u32 * 7) % 256) as u8;
        let t = box_downscale(&tile(w, h, px), d);
        assert_eq!(
            (t.width, t.height, t.data.len()),
            (ow, oh, (ow * oh * 3) as usize)
        );
        for oy in 0..oh {
            for ox in 0..ow {
                for c in 0..3 {
                    let (mut sum, mut n) = (0u32, 0u32);
                    for y in oy * d..((oy + 1) * d).min(h) {
                        for x in ox * d..((ox + 1) * d).min(w) {
                            sum += u32::from(px(x, y, c));
                            n += 1;
                        }
                    }
                    let want = ((sum + n / 2) / n) as u8;
                    assert_eq!(
                        t.data[((oy * ow + ox) * 3) as usize + c],
                        want,
                        "({ox}, {oy}) {c}"
                    );
                }
            }
        }
    }

    #[test]
    fn box_downscale_rounds_half_up() {
        let t = tile(2, 1, |x, _, c| [[0, 0, 254], [1, 2, 255]][x as usize][c]);
        assert_eq!(box_downscale(&t, 2).data, [1, 1, 255]);
        let t = tile(2, 2, |x, y, _| u8::from(x == 1 && y == 1));
        assert_eq!(box_downscale(&t, 2).data, [0, 0, 0]);
        let t = tile(2, 2, |x, y, _| if x + y > 0 { 255 } else { 254 });
        assert_eq!(box_downscale(&t, 2).data, [255, 255, 255]);
    }

    /// The stream `with_stream` hands its decoder.
    fn built(data: &[u8], tables: Option<&[u8]>, coding: Coding) -> Vec<u8> {
        let mut got = Vec::new();
        let r = with_stream(data, tables, coding, |s| {
            got = s.to_vec();
            Err(decode_err(CodecName::Jpeg, "stop"))
        });
        assert!(r.is_err());
        got
    }

    #[rstest::rstest]
    #[case::bare(&[0xff, 0xd8, 1, 2], None, Coding::Auto, &[0xff, 0xd8, 1, 2])]
    #[case::no_soi(&[1, 2], None, Coding::Auto, &[0xff, 0xd8, 1, 2])]
    #[case::empty(&[], None, Coding::Auto, &[0xff, 0xd8])]
    #[case::tables(&[0xff, 0xd8, 9], Some(&[0xff, 0xd8, 5, 6, 0xff, 0xd9][..]), Coding::Auto, &[0xff, 0xd8, 5, 6, 9])]
    #[case::tables_without_soi_eoi(&[9], Some(&[5, 6][..]), Coding::Auto, &[0xff, 0xd8, 5, 6, 9])]
    #[case::tables_soi_eoi_only(&[9], Some(&[0xff, 0xd8, 0xff, 0xd9][..]), Coding::Auto, &[0xff, 0xd8, 9])]
    #[case::eoi_inside_tables_kept(&[9], Some(&[0xff, 0xd9, 5][..]), Coding::Auto, &[0xff, 0xd8, 0xff, 0xd9, 5, 9])]
    #[case::only_one_soi_stripped(&[0xff, 0xd8, 0xff, 0xd8, 9], None, Coding::Auto, &[0xff, 0xd8, 0xff, 0xd8, 9])]
    fn streams_are_soi_tables_then_data(
        #[case] data: &[u8],
        #[case] tables: Option<&[u8]>,
        #[case] coding: Coding,
        #[case] want: &[u8],
    ) {
        assert_eq!(built(data, tables, coding), want);
    }

    #[rstest::rstest]
    #[case::rgb(Coding::Rgb, 0)]
    #[case::ycbcr(Coding::YCbCr, 1)]
    fn coded_streams_carry_an_adobe_marker(#[case] coding: Coding, #[case] transform: u8) {
        let got = built(&[0xff, 0xd8, 7], Some(&[0xff, 0xd8, 5, 0xff, 0xd9]), coding);
        let mut want = vec![0xff, 0xd8, 0xff, 0xee, 0, 14];
        want.extend_from_slice(b"Adobe");
        want.extend_from_slice(&[0, 0x64, 0, 0, 0, 0, transform, 5, 7]);
        assert_eq!(got, want);
        // a reused scratch buffer: the next stream holds nothing of this one
        assert_eq!(built(&[3], None, Coding::Auto), [0xff, 0xd8, 3]);
    }
}

#[cfg(all(test, feature = "turbojpeg"))]
mod decode_tests {
    use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
    use zune_jpeg::JpegDecoder;

    use super::{super::header::parse_header, super::zune::check_scan_data, *};
    use crate::codecs::env::{TestEnv, TestTile};

    /// The decoders with the codec tests' arguments, on the C back-ends that are built (the
    /// default when they are), buffers and limits of their own.
    fn native(f: impl FnOnce(Env<'_>) -> Result<Tile>) -> Result<TestTile> {
        let t = TestEnv::new();
        f(t.native()).map(TestTile::from)
    }

    fn decode(
        data: &[u8],
        tables: Option<&[u8]>,
        coding: Coding,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        native(|e| super::decode(e, data, tables, coding, declared))
    }

    fn decode_reduced(
        data: &[u8],
        tables: Option<&[u8]>,
        coding: Coding,
        shift: u32,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        native(|e| super::decode_reduced(e, data, tables, coding, shift, declared))
    }

    fn decode_deep(
        data: &[u8],
        coding: Coding,
        stored: u32,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        native(|e| super::decode_deep(e, data, coding, stored, declared))
    }

    fn decode_stream(stream: &[u8], declared: Option<(u32, u32)>) -> Result<TestTile> {
        native(|e| super::decode_stream(e, stream, declared))
    }

    fn decode_scaled(stream: &[u8], denom: u32, declared: Option<(u32, u32)>) -> Result<TestTile> {
        native(|e| super::decode_scaled(e, stream, denom, declared))
    }

    fn decode_stream_zune(stream: &[u8], declared: Option<(u32, u32)>) -> Result<TestTile> {
        native(|e| super::decode_stream_zune(e, stream, declared))
    }

    fn box_downscale(t: &TestTile, d: u32) -> TestTile {
        let t = Tile::vec(t.width, t.height, t.data.clone());
        super::box_downscale(&t, d).into()
    }

    /// A smooth RGB gradient, JPEG-encoded by libjpeg-turbo.
    fn jpeg(w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
        let px: Vec<u8> = (0..w * h)
            .flat_map(|i| [(i % w * 255 / w) as u8, (i / w * 255 / h) as u8, 128])
            .collect();
        let img = turbojpeg::Image {
            pixels: &px[..],
            width: w,
            pitch: w * 3,
            height: h,
            format: turbojpeg::PixelFormat::RGB,
        };
        (
            turbojpeg::compress(img, 95, turbojpeg::Subsamp::None)
                .unwrap()
                .to_vec(),
            px,
        )
    }

    /// A stream declaring 60000 x 60000 pixels in its frame header is refused before anything
    /// is allocated for it, by both decoders.
    #[test]
    fn huge_frames_are_refused_before_decoding() {
        let (mut j, _) = jpeg(64, 48);
        let sof = (0..j.len() - 1)
            .find(|&i| j[i] == 0xff && j[i + 1] == 0xc0)
            .unwrap();
        // SOF0: FF C0, length, precision, height, width
        j[sof + 5..sof + 9].copy_from_slice(&[0xea, 0x60, 0xea, 0x60]);
        let e = decode_stream(&j, None).err().unwrap().to_string();
        assert!(e.contains("60000x60000"), "{e}");
        let e = decode_stream_zune(&j, None).err().unwrap().to_string();
        assert!(e.contains("60000x60000"), "{e}");
    }

    /// A frame larger, on either side, than the size its container declares is refused before
    /// decoding by both decoders, at any scale and through every entry point, the error naming
    /// both sizes; the declared size or no declared size decodes as before.
    #[test]
    fn frames_larger_than_declared_are_refused() {
        let (j, _) = jpeg(64, 48);
        let want = "corrupt file: JPEG frame 64x48 larger than the";
        for declared in [(63, 48), (64, 47), (24, 16)] {
            let (dw, dh) = declared;
            let both = format!("{want} {dw}x{dh} declared");
            let d = Some(declared);
            let errs = [
                decode_stream(&j, d).err(),
                decode_stream_zune(&j, d).err(),
                decode(&j, None, Coding::YCbCr, d).err(),
                decode_reduced(&j, None, Coding::Auto, 2, d).err(),
                decode_scaled(&j, 8, d).err(),
                decode_deep(&j, Coding::Auto, 8, d).err(),
            ];
            for (i, e) in errs.into_iter().enumerate() {
                let e = e.unwrap_or_else(|| panic!("entry point {i}: decoded"));
                assert!(matches!(e, Error::Corrupt(_)), "{i}: {e:?}");
                assert_eq!(e.to_string(), both, "entry point {i}");
            }
        }
        let full = decode_stream(&j, None).unwrap();
        for declared in [(64, 48), (65, 48), (512, 512)] {
            let d = Some(declared);
            assert_eq!(decode_stream(&j, d).unwrap().data, full.data);
            assert_eq!(
                decode_stream_zune(&j, d).unwrap().data,
                decode_stream_zune(&j, None).unwrap().data
            );
            assert_eq!(decode(&j, None, Coding::Auto, d).unwrap().data, full.data);
            let t = decode_reduced(&j, None, Coding::Auto, 1, d).unwrap();
            assert_eq!((t.width, t.height), (32, 24));
        }
    }

    #[test]
    fn decodes_full_and_scaled() {
        let (j, px) = jpeg(64, 48);
        let t = decode_stream(&j, None).unwrap();
        assert_eq!((t.width, t.height), (64, 48));
        let err: u64 = t
            .data
            .iter()
            .zip(&px)
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum();
        assert!(
            err < (px.len() as u64) * 3,
            "mean error {} too large",
            err as f64 / px.len() as f64
        );
        for (d, size) in [(2, (32, 24)), (4, (16, 12)), (8, (8, 6))] {
            let t = decode_scaled(&j, d, None).unwrap();
            assert_eq!((t.width, t.height), size, "1/{d}");
        }
    }

    #[test]
    fn reduced_decodes_average_the_full_one() {
        let (j, _) = jpeg(64, 48);
        let full = decode_stream(&j, None).unwrap();
        for coding in [Coding::Auto, Coding::YCbCr] {
            for shift in 1..=3 {
                let d = 1 << shift;
                let t = decode_reduced(&j, None, coding, shift, None).unwrap();
                let boxed = box_downscale(&full, d);
                assert_eq!((t.width, t.height), (boxed.width, boxed.height), "1/{d}");
                let err: u64 = t
                    .data
                    .iter()
                    .zip(&boxed.data)
                    .map(|(a, b)| u64::from(a.abs_diff(*b)))
                    .sum();
                assert!(
                    err < (t.data.len() as u64) * 3,
                    "1/{d}: mean error {}",
                    err as f64 / t.data.len() as f64
                );
            }
        }
        // a shift past 1/8 is 1/8
        let t = decode_reduced(&j, None, Coding::Auto, 7, None).unwrap();
        assert_eq!((t.width, t.height), (8, 6));
        // a stream that does not decode fails at any scale
        assert!(decode_reduced(&j[..j.len() / 3], None, Coding::Auto, 2, None).is_err());
    }

    #[test]
    fn header_of_a_real_stream() {
        let (j, _) = jpeg(32, 16);
        let h = parse_header(&j).unwrap().expect("complete header");
        // 4:4:4 (Subsamp::None): one 8x8 block an MCU
        assert_eq!(
            (h.width, h.height, h.restart_interval, h.mcu_w, h.mcu_h),
            (32, 16, 0, 8, 8)
        );
        // the header ends with the SOS segment, entropy-coded data after it
        let sos = (0..j.len() - 1)
            .find(|&i| j[i..i + 2] == [0xff, 0xda])
            .unwrap();
        let sos_len = u16::from_be_bytes([j[sos + 2], j[sos + 3]]) as usize;
        assert_eq!(h.len, sos + 2 + sos_len);
        assert!(
            parse_header(&j[..20]).unwrap().is_none(),
            "a header cut short asks for more bytes"
        );
    }

    /// A stream whose EOI is cut or followed by padding: both decoders give the intact stream's
    /// pixels (libjpeg-turbo warns, "premature end"; a warning is not damage the pixels show).
    /// A slide must not read on one codec setting and fail on the other.
    #[rstest::rstest]
    #[case::no_eoi(2, &[])]
    #[case::zero_padding_after_eoi(0, &[0; 16])]
    #[case::ff_padding_after_eoi(0, &[0xff; 3])]
    fn stream_ends_decode_like_the_intact_stream(#[case] cut: usize, #[case] pad: &[u8]) {
        let (j, _) = jpeg(64, 48);
        assert_eq!(&j[j.len() - 2..], [0xff, 0xd9]);
        let intact = decode_stream(&j, None).unwrap();
        let mut k = j[..j.len() - cut].to_vec();
        k.extend_from_slice(pad);
        // libjpeg-turbo warns on a stream without EOI (tj3Decompress8 fails on warnings): the
        // Native path ends the stream itself, so both codecs read it
        let turbo = decode_stream(&k, None).unwrap();
        let zune = decode_stream_zune(&k, None).unwrap();
        assert!(
            turbo.data == intact.data,
            "libjpeg-turbo: pixels differ from the intact stream"
        );
        let zune_intact = decode_stream_zune(&j, None).unwrap();
        assert!(
            zune.data == zune_intact.data,
            "zune-jpeg: pixels differ from the intact stream"
        );
        let max = turbo
            .data
            .iter()
            .zip(&zune.data)
            .map(|(x, y)| x.abs_diff(*y))
            .max();
        assert!(max <= Some(3), "decoders differ by {max:?}");
    }

    /// A frame header of height 0 (DNL, which neither decoder reads) or width 0 is a clean
    /// decode error from both decoders, at any scale.
    #[rstest::rstest]
    #[case::height_0(0, 64)]
    #[case::width_0(48, 0)]
    #[case::both_0(0, 0)]
    fn empty_frames_are_errors(#[case] h: u16, #[case] w: u16) {
        let (mut j, _) = jpeg(64, 48);
        let sof = (0..j.len() - 1)
            .find(|&i| j[i] == 0xff && j[i + 1] == 0xc0)
            .unwrap();
        j[sof + 5..sof + 9].copy_from_slice(&[h.to_be_bytes(), w.to_be_bytes()].concat());
        for d in [1, 2, 8] {
            match decode_scaled(&j, d, None) {
                Err(Error::Decode {
                    codec: CodecName::Jpeg,
                    ..
                }) => {}
                other => panic!("turbo 1/{d}: {:?}", other.map(|t| (t.width, t.height))),
            }
        }
        match decode_stream_zune(&j, None) {
            Err(Error::Decode {
                codec: CodecName::Jpeg,
                ..
            }) => {}
            other => panic!("zune: {:?}", other.map(|t| (t.width, t.height))),
        }
    }

    /// A stream cut inside its scan is an error from both decoders: zune-jpeg in strict mode
    /// refuses what libjpeg-turbo warns about. (Not when an EOI follows the cut: zune-jpeg,
    /// strict or not, ends the scan at a marker and decodes the rest of the frame as zeros;
    /// `check_scan_data` refuses scans too short for their blocks only.)
    #[test]
    fn streams_cut_mid_scan_are_errors() {
        let (j, _) = jpeg(64, 48);
        let scan = parse_header(&j).unwrap().unwrap().len;
        let k = &j[..scan + (j.len() - 2 - scan) / 2];
        for d in [1, 2, 8] {
            match decode_scaled(k, d, None) {
                Err(Error::Decode {
                    codec: CodecName::Jpeg,
                    ..
                }) => {}
                other => panic!("turbo 1/{d}: {:?}", other.map(|t| (t.width, t.height))),
            }
        }
        match decode_stream_zune(k, None) {
            Err(Error::Decode {
                codec: CodecName::Jpeg,
                ..
            }) => {}
            other => panic!("zune: {:?}", other.map(|t| (t.width, t.height))),
        }
    }

    /// The intact stream decodes in strict mode as it did in lenient mode, pixel for pixel.
    #[test]
    fn strict_mode_keeps_the_pixels_of_valid_streams() {
        let (j, _) = jpeg(64, 48);
        let strict = decode_stream_zune(&j, None).unwrap();
        let opts = DecoderOptions::new_fast()
            .jpeg_set_out_colorspace(ColorSpace::RGB)
            .set_strict_mode(false);
        let lenient = JpegDecoder::new_with_options(ZCursor::new(&j[..]), opts)
            .decode()
            .unwrap();
        assert!(strict.data == lenient, "strict and lenient pixels differ");
    }

    /// Fuzz input (target `jpeg`, pure codecs): 2 KiB declaring a 40417 x 2064 frame whose scan
    /// ends early. Lenient zune-jpeg filled what the stream lacked, decoding the whole frame
    /// (15 s under AddressSanitizer), and returned Ok; libjpeg-turbo refuses it. Both refuse it.
    #[test]
    fn short_stream_of_a_large_frame_is_refused() {
        // the first byte is the target's mode: 1, Coding::Rgb, whole stream
        let j = &include_bytes!("../../../fuzz/regressions/jpeg/zune-short-wide-frame")[1..];
        assert!(decode_stream_zune(j, None).is_err());
        assert!(decode(j, None, Coding::Rgb, None).is_err());
    }

    /// Fuzz inputs (target `jpeg`, pure codecs): SOF0 frames of 47 to 101 million pixels whose
    /// scan holds a few hundred bytes, then an EOI. zune-jpeg, strict or not, ended the scan at
    /// the EOI and decoded the rest of the frame as zeros (seconds); libjpeg-turbo refuses
    /// them. A block takes at least 2 bits: refused before decoding, the error naming both.
    #[rstest::rstest]
    #[case::frame_4151x11316(&include_bytes!("../../../fuzz/regressions/jpeg/zune-eoi-mid-scan-4151x11316")[..], "for 2203155 blocks")]
    #[case::frame_24600x4112(&include_bytes!("../../../fuzz/regressions/jpeg/zune-eoi-mid-scan-24600x4112")[..], "for 4741650 blocks")]
    #[case::frame_61384x1480(&include_bytes!("../../../fuzz/regressions/jpeg/zune-eoi-mid-scan-61384x1480")[..], "for 4258515 blocks")]
    fn scans_too_short_for_their_blocks_are_refused(#[case] input: &[u8], #[case] want: &str) {
        // the first byte is the target's mode
        let j = &input[1..];
        let t = std::time::Instant::now();
        let e = decode_stream_zune(j, None).err().unwrap();
        assert!(
            t.elapsed() < std::time::Duration::from_secs(1),
            "refused at once"
        );
        assert!(matches!(e, Error::Corrupt(_)), "{e:?}");
        let e = e.to_string();
        assert!(e.contains("bytes of scan data") && e.contains(want), "{e}");
        assert!(
            decode_stream(j, None).is_err(),
            "libjpeg-turbo refuses it too"
        );
    }

    /// A scan cut to a few bytes then ended by an EOI: zune-jpeg decoded the frame from them
    /// (zeros after the cut); refused, for every subsampling. The intact streams pass.
    #[rstest::rstest]
    #[case::ycc_444(turbojpeg::Subsamp::None)]
    #[case::ycc_420(turbojpeg::Subsamp::Sub2x2)]
    #[case::ycc_422(turbojpeg::Subsamp::Sub2x1)]
    #[case::grey(turbojpeg::Subsamp::Gray)]
    fn scans_cut_before_an_eoi_are_refused(#[case] sub: turbojpeg::Subsamp) {
        let px: Vec<u8> = (0..256 * 128 * 3).map(|i| (i * 7 % 251) as u8).collect();
        let img = turbojpeg::Image {
            pixels: &px[..],
            width: 256,
            pitch: 256 * 3,
            height: 128,
            format: turbojpeg::PixelFormat::RGB,
        };
        let j = turbojpeg::compress(img, 90, sub).unwrap().to_vec();
        assert!(check_scan_data(&j).is_ok());
        assert!(decode_stream_zune(&j, None).is_ok());
        let scan = parse_header(&j).unwrap().unwrap().len;
        let cut = [&j[..scan + 16], &[0xff, 0xd9][..]].concat();
        match decode_stream_zune(&cut, None) {
            Err(e @ Error::Corrupt(_)) => {
                assert!(e.to_string().contains("16 bytes of scan data for"), "{e}")
            }
            other => panic!("{:?}", other.map(|t| (t.width, t.height))),
        }
    }

    /// The bound only counts what each block must code: the shortest DC and AC codes of the
    /// tables a scan names (1 bit each when a stream defines none), whatever the restart
    /// markers and stuffed bytes. Progressive frames are not bounded (an EOB run codes many
    /// blocks in a few bits).
    #[test]
    fn scan_data_bounds() {
        // 16 x 16 grey, one table each of codes of 3 bits: 4 blocks of at least 6 bits, 3 bytes
        let sof = |m: u8| [0xff, m, 0, 11, 8, 0, 16, 0, 16, 1, 1, 0x11, 0].to_vec();
        let mut dht = vec![0xff, 0xc4, 0, 2 + 2 * 18];
        for class in [0x00, 0x10] {
            dht.push(class);
            dht.extend_from_slice(&[0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        }
        let sos = [0xff, 0xda, 0, 8, 1, 1, 0x00, 0, 63, 0];
        let stream = |m: u8, tables: bool, data: &[u8]| {
            let mut v = vec![0xff, 0xd8];
            if tables {
                v.extend_from_slice(&dht);
            }
            v.extend(sof(m));
            v.extend_from_slice(&sos);
            v.extend_from_slice(data);
            v.extend_from_slice(&[0xff, 0xd9]);
            v
        };
        assert!(check_scan_data(&stream(0xc0, true, &[0; 3])).is_ok());
        let e = check_scan_data(&stream(0xc0, true, &[0; 2])).unwrap_err();
        assert_eq!(
            e.to_string(),
            "corrupt file: JPEG: 2 bytes of scan data for 4 blocks, which take at least 3 bytes"
        );
        // stuffed bytes and restart markers count as bytes
        assert!(check_scan_data(&stream(0xc1, true, &[0xff, 0x00, 0xff, 0xd0])).is_ok());
        // without tables: 2 bits a block
        assert!(check_scan_data(&stream(0xc0, false, &[0])).is_ok());
        assert!(check_scan_data(&stream(0xc0, false, &[])).is_err());
        // progressive: not bounded
        assert!(check_scan_data(&stream(0xc2, true, &[])).is_ok());
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(decode_stream(&[0xff, 0xd8, 1, 2, 3], None).is_err());
        assert!(decode(&[0, 1, 2], None, Coding::Rgb, None).is_err());
    }

    /// `j` cut before its scan, ended by an EOI: a frame header and no scan.
    fn without_scan(j: &[u8]) -> Vec<u8> {
        let sos = (0..j.len() - 1)
            .find(|&i| j[i..i + 2] == [0xff, 0xda])
            .unwrap();
        [&j[..sos], &[0xff, 0xd9][..]].concat()
    }

    /// Fuzz crash (target `bundle`, a DICOM series): on one thread, a stream libjpeg-turbo
    /// failed on (a frame header, no scan) left the thread's handle mid-stream, the next
    /// stream's header then "succeeded" with the sizes of the failed or an earlier stream, the
    /// buffer was sized from those and the larger stream written past it (heap overflow; a
    /// write at address 1 for a 0 x 0 size). Now, on one thread: a small stream, streams
    /// failing before and inside libjpeg-turbo's header, then a larger stream: the failures
    /// are errors, the larger stream decodes whole, to the pixels a fresh thread gives.
    #[test]
    fn a_failed_stream_does_not_size_the_next_one() {
        let (small, _) = jpeg(8, 8);
        let (large, _) = jpeg(512, 512);
        let no_scan = without_scan(&small);
        // a frame header of 0 components in a segment of 3: libjpeg-turbo's header fails,
        // after this crate's frame header check passed
        let mut bad_sof = small.clone();
        let sof = (0..bad_sof.len() - 1)
            .find(|&i| bad_sof[i] == 0xff && bad_sof[i + 1] == 0xc0)
            .unwrap();
        bad_sof[sof + 9] = 0;
        let want = std::thread::spawn({
            let large = large.clone();
            move || decode_stream(&large, None).unwrap().data.to_vec()
        })
        .join()
        .unwrap();
        assert_eq!(want.len(), 512 * 512 * 3);
        std::thread::spawn(move || {
            for bad in [&no_scan, &bad_sof] {
                for d in [1, 2] {
                    let t = decode_scaled(&small, d, None).unwrap();
                    assert_eq!((t.width, t.height), (8 / d, 8 / d));
                    assert!(decode_scaled(bad, d, None).is_err(), "1/{d}");
                    assert!(decode_deep(bad, Coding::Auto, 8, None).is_err());
                    let t = decode_scaled(&large, d, None).unwrap();
                    assert_eq!((t.width, t.height), (512 / d, 512 / d), "1/{d}");
                    assert_eq!(t.data.len(), (512 / d * 512 / d * 3) as usize);
                    if d == 1 {
                        assert!(t.data[..] == want[..], "pixels of a fresh thread");
                    }
                }
            }
        })
        .join()
        .unwrap();
    }

    /// The frame size libjpeg-turbo reads must be the frame header's: the stream and the
    /// copy it decodes are the same bytes, a difference is a parser disagreement, refused.
    #[test]
    fn frames_without_a_scan_or_empty_are_refused_before_libjpeg_turbo() {
        let (j, _) = jpeg(16, 16);
        let e = decode_stream(&without_scan(&j), None).err().unwrap();
        assert_eq!(
            e.to_string(),
            "JPEG decode error: JPEG: EOI before the scan"
        );
        assert!(decode_stream(&j[..20], None).is_err());
    }
}

/// 12-bit and lossless streams written by libjpeg-turbo's TurboJPEG 3 encoder.
#[cfg(all(test, feature = "turbojpeg"))]
mod deep_tests {
    use super::{
        testing::{encode, gradient},
        *,
    };
    use crate::codecs::env::{TestEnv, TestTile};

    /// The decoders with the codec tests' arguments, on the C back-ends that are built (the
    /// default when they are), buffers and limits of their own.
    fn native(f: impl FnOnce(Env<'_>) -> Result<Tile>) -> Result<TestTile> {
        let t = TestEnv::new();
        f(t.native()).map(TestTile::from)
    }

    fn decode(
        data: &[u8],
        tables: Option<&[u8]>,
        coding: Coding,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        native(|e| super::decode(e, data, tables, coding, declared))
    }

    fn decode_reduced(
        data: &[u8],
        tables: Option<&[u8]>,
        coding: Coding,
        shift: u32,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        native(|e| super::decode_reduced(e, data, tables, coding, shift, declared))
    }

    fn decode_deep(
        data: &[u8],
        coding: Coding,
        stored: u32,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        native(|e| super::decode_deep(e, data, coding, stored, declared))
    }

    fn decode_stream(stream: &[u8], declared: Option<(u32, u32)>) -> Result<TestTile> {
        native(|e| super::decode_stream(e, stream, declared))
    }

    fn decode_scaled(stream: &[u8], denom: u32, declared: Option<(u32, u32)>) -> Result<TestTile> {
        native(|e| super::decode_scaled(e, stream, denom, declared))
    }

    fn decode_stream_zune(stream: &[u8], declared: Option<(u32, u32)>) -> Result<TestTile> {
        native(|e| super::decode_stream_zune(e, stream, declared))
    }

    fn decode_deep_stream(
        s: &[u8],
        stored: u32,
        turbo: bool,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        let t = TestEnv::new();
        let env = Env {
            turbo,
            ..t.native()
        };
        super::decode_deep_stream(env, s, stored, declared).map(TestTile::from)
    }

    /// The expected RGB of `px` reduced by `shift` bits.
    fn reduced(px: &[u16], comps: usize, shift: u32) -> Vec<u8> {
        px.chunks_exact(comps)
            .flat_map(|p| {
                let c = |i: usize| (p[i.min(comps - 1)] >> shift).min(255) as u8;
                [c(0), c(1), c(2)]
            })
            .collect()
    }

    #[test]
    fn lossless_streams_reduce_exactly() {
        let (w, h) = (40, 24);
        // (components, precision, BitsStored, shift)
        for (comps, precision, stored, shift) in [
            (3, 16, 16, 8),
            (1, 16, 16, 8),
            (3, 12, 12, 4),
            (1, 10, 10, 2),
            (3, 8, 8, 0),
            (1, 8, 8, 0),
        ] {
            let px = gradient(w, h, comps, precision as u32);
            let j = encode(&px, w, comps, precision, true);
            let t = decode_deep(&j, Coding::Rgb, stored, None).unwrap();
            assert_eq!((t.width, t.height), (w as u32, h as u32));
            assert_eq!(
                t.data,
                reduced(&px, comps, shift),
                "{comps} x {precision} bits"
            );
        }
    }

    /// 16-bit stream holding 12-bit values (BitsStored 12): scaled by BitsStored, not by the
    /// stream precision; a BitsStored above the precision is the precision.
    #[test]
    fn bits_stored_picks_the_shift() {
        let (w, h) = (16, 8);
        let px = gradient(w, h, 3, 12);
        let j = encode(&px, w, 3, 16, true);
        assert_eq!(
            decode_deep(&j, Coding::Rgb, 12, None).unwrap().data,
            reduced(&px, 3, 4)
        );
        let j = encode(&px, w, 3, 12, true);
        assert_eq!(
            decode_deep(&j, Coding::Rgb, 16, None).unwrap().data,
            reduced(&px, 3, 4)
        );
        // values above BitsStored saturate
        let j = encode(&gradient(w, h, 3, 16), w, 3, 16, true);
        let t = decode_deep(&j, Coding::Rgb, 12, None).unwrap();
        assert_eq!(&t.data[(w * h - 1) * 3..], [255, 255, 255]);
    }

    #[test]
    fn twelve_bit_dct_streams() {
        let (w, h) = (64, 48);
        for (comps, coding) in [(3, Coding::YCbCr), (1, Coding::YCbCr)] {
            let px = gradient(w, h, comps, 12);
            let j = encode(&px, w, comps, 12, false);
            assert_eq!(
                j[(0..j.len() - 1)
                    .find(|&i| j[i..i + 2] == [0xff, 0xc1])
                    .unwrap()
                    + 4],
                12
            );
            let t = decode_deep(&j, coding, 12, None).unwrap();
            let want = reduced(&px, comps, 4);
            let err = t
                .data
                .iter()
                .zip(&want)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .max();
            assert!(err.unwrap() <= 3, "{comps} components: max error {err:?}");
        }
        // an 8-bit DCT stream takes the usual path
        let px = gradient(w, h, 3, 8);
        let j = encode(&px, w, 3, 8, false);
        assert_eq!(
            decode_deep(&j, Coding::YCbCr, 16, None).unwrap().data,
            decode(&j, None, Coding::YCbCr, None).unwrap().data
        );
    }

    #[test]
    fn without_libjpeg_turbo_they_are_unsupported() {
        let j = encode(&gradient(8, 8, 3, 16), 8, 3, 16, true);
        assert!(matches!(
            decode_deep_stream(&j, 16, false, None),
            Err(e @ Error::Decode { .. }) if e.to_string().contains("unsupported")
        ));
        let j = encode(&gradient(8, 8, 1, 12), 8, 1, 12, false);
        assert!(matches!(
            decode_deep_stream(&j, 12, false, None),
            Err(e @ Error::Decode { .. }) if e.to_string().contains("unsupported")
        ));
        // zune-jpeg itself refuses them
        assert!(decode_stream_zune(&j, None).is_err());
    }

    /// Lossless decoding does no colour conversion: YCbCr samples are refused, not shown as RGB.
    #[test]
    fn lossless_ycbcr_is_refused() {
        let mut j = encode(&gradient(8, 8, 3, 16), 8, 3, 16, true);
        // the encoder's own Adobe segment (RGB) out: the stream's colours follow the caller's
        let app14 = (0..j.len() - 1)
            .find(|&i| j[i..i + 2] == [0xff, 0xee])
            .unwrap();
        let len = u16::from_be_bytes([j[app14 + 2], j[app14 + 3]]) as usize;
        j.drain(app14..app14 + 2 + len);
        assert!(decode_deep(&j, Coding::Rgb, 16, None).is_ok());
        assert!(matches!(
            decode_deep(&j, Coding::YCbCr, 16, None),
            Err(e @ Error::Decode { .. }) if e.to_string().contains("unsupported")
        ));
    }

    /// Frame sizes are bounded before decoding: the 16-bit samples take twice the bytes.
    #[test]
    fn huge_or_broken_streams_fail_cleanly() {
        let mut j = encode(&gradient(16, 16, 3, 16), 16, 3, 16, true);
        let sof = (0..j.len() - 1)
            .find(|&i| j[i..i + 2] == [0xff, 0xc3])
            .unwrap();
        for (side, msg) in [(60000u16, "60000x60000"), (10000, "10000x10000")] {
            let mut k = j.clone();
            k[sof + 5..sof + 9].copy_from_slice(&[side.to_be_bytes(), side.to_be_bytes()].concat());
            let e = decode_deep(&k, Coding::Rgb, 16, None)
                .err()
                .unwrap()
                .to_string();
            assert!(e.contains(msg), "{e}");
        }
        // cut short, garbage after the header
        assert!(decode_deep(&j[..j.len() / 2], Coding::Rgb, 16, None).is_err());
        let n = j.len();
        j[n / 2..n - 2].fill(0xff);
        let _ = decode_deep(&j, Coding::Rgb, 16, None);
        assert!(decode_deep(&[0xff, 0xd8, 0xff], Coding::Rgb, 16, None).is_err());
    }
}

/// Streams of any precision for tests, written by libjpeg-turbo.
#[cfg(all(test, feature = "turbojpeg"))]
pub(crate) mod testing {
    use turbojpeg::raw;

    use super::super::turbo::ffi::{Compressor, Format, Samples};

    /// `px` (`comps` samples a pixel: 1 grey, 3 RGB) compressed at `precision` bits, lossless
    /// (predictor 1) or at quality 95.
    pub(crate) fn encode(
        px: &[u16],
        w: usize,
        comps: usize,
        precision: i32,
        lossless: bool,
    ) -> Vec<u8> {
        let h = px.len() / w / comps;
        let (fmt, subsamp) = if comps == 1 {
            (Format::Gray, raw::TJSAMP_TJSAMP_GRAY)
        } else {
            (Format::Rgb, raw::TJSAMP_TJSAMP_444)
        };
        let mut c = Compressor::new();
        c.set(raw::TJPARAM_TJPARAM_PRECISION, precision);
        c.set(raw::TJPARAM_TJPARAM_SUBSAMP, subsamp);
        if lossless {
            c.set(raw::TJPARAM_TJPARAM_LOSSLESS, 1);
            c.set(raw::TJPARAM_TJPARAM_LOSSLESSPSV, 1);
        } else {
            c.set(raw::TJPARAM_TJPARAM_QUALITY, 95);
        }
        if precision <= 8 {
            let b: Vec<u8> = px.iter().map(|&v| v as u8).collect();
            c.compress(Samples::Bits8(&b), w, h, fmt)
        } else if precision <= 12 {
            let b: Vec<i16> = px.iter().map(|&v| v as i16).collect();
            c.compress(Samples::Bits12(&b), w, h, fmt)
        } else {
            c.compress(Samples::Bits16(px), w, h, fmt)
        }
    }

    /// An 8-bit RGB gradient of `w` x `h`, 4:4:4 at quality 90, with a restart marker after
    /// every MCU row (segments of `w` x 8).
    pub(crate) fn restart_stream(w: usize, h: usize) -> Vec<u8> {
        let px: Vec<u8> = gradient(w, h, 3, 8).iter().map(|&v| v as u8).collect();
        let mut c = Compressor::new();
        c.set(raw::TJPARAM_TJPARAM_SUBSAMP, raw::TJSAMP_TJSAMP_444);
        c.set(raw::TJPARAM_TJPARAM_QUALITY, 90);
        c.set(raw::TJPARAM_TJPARAM_RESTARTROWS, 1);
        c.compress(Samples::Bits8(&px), w, h, Format::Rgb)
    }

    /// A gradient over the whole range of `bits`-bit samples.
    pub(crate) fn gradient(w: usize, h: usize, comps: usize, bits: u32) -> Vec<u16> {
        let max = (1u32 << bits) - 1;
        (0..w * h)
            .flat_map(|i| {
                let (x, y) = ((i % w) as u32, (i / w) as u32);
                [
                    x * max / (w as u32 - 1),
                    y * max / (h as u32 - 1),
                    (x + y) * max / (w + h - 2) as u32,
                ]
                .into_iter()
                .take(comps)
                .map(|v| v as u16)
            })
            .collect()
    }
}
