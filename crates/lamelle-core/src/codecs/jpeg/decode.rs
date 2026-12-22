//! JPEG tiles: abbreviated streams (TIFF JPEGTables), streams coded in RGB, decode into the tile
//! buffer that the cache keeps. lamelle-jpeg decodes them.

use std::cell::RefCell;

use crate::core::{
    error::{CodecName, Error, Result, decode_err},
    geom::Rect,
    pixel::box_downscale_rgb8,
    source::JpegColor as Coding,
};

use super::{
    super::env::{Env, Tile},
    header::parse_header,
    rust,
};

thread_local! {
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Builds one complete stream from optional shared tables and a tile stream, then decodes it.
/// `coding`: what the container says the components are, whatever the stream's own markers say.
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
        return decode_stream(env, data, coding, declared);
    }
    with_stream(data, tables, |s| decode_stream(env, s, coding, declared))
}

/// [`decode`] at 1/2^`shift` scale (`shift` 0 to 3): libjpeg's DCT scaling, which skips most of
/// the inverse DCT; sizes round up like libjpeg's. A stream libjpeg will not scale (lossless) is
/// decoded whole and box-averaged.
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
    let scaled = |s: &[u8]| decode_scaled(env, s, denom, coding, declared);
    let t = if tables.is_none() && coding == Coding::Auto {
        scaled(data)
    } else {
        with_stream(data, tables, scaled)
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

/// Runs `f` on one complete stream: SOI, the tables, the tile stream. `data` itself when it is
/// one already.
fn with_stream(
    data: &[u8],
    tables: Option<&[u8]>,
    f: impl FnOnce(&[u8]) -> Result<Tile>,
) -> Result<Tile> {
    if tables.is_none() && data.starts_with(&[0xff, 0xd8]) {
        return f(data);
    }
    SCRATCH.with_borrow_mut(|buf| {
        buf.clear();
        buf.extend_from_slice(&[0xff, 0xd8]);
        if let Some(t) = tables {
            buf.extend_from_slice(table_segments(t));
        }
        buf.extend_from_slice(data.strip_prefix(&[0xff, 0xd8]).unwrap_or(data));
        f(buf)
    })
}

/// The table segments of a tables-only stream (SOI, segments, EOI; either marker may be missing).
/// What follows the EOI is dropped (some writers pad the tables to an even length): kept with
/// the EOI, it would end the joined stream before its scan.
fn table_segments(tables: &[u8]) -> &[u8] {
    let t = tables.strip_prefix(&[0xff, 0xd8]).unwrap_or(tables);
    let mut at = 0;
    while let [0xff, marker, rest @ ..] = &t[at..] {
        match marker {
            0xd9 => return &t[..at],
            // a fill byte before the marker
            0xff => at += 1,
            // markers without a segment: TEM, RST0 to RST7, SOI
            0x01 | 0xd0..=0xd8 => at += 2,
            _ => {
                let Some(len) = rest.first_chunk::<2>() else {
                    break;
                };
                let next = at + 2 + usize::from(u16::from_be_bytes(*len));
                if next > t.len() {
                    break;
                }
                at = next;
            }
        }
    }
    // segments that cannot be walked: the decoder judges them
    t.strip_suffix(&[0xff, 0xd9]).unwrap_or(t)
}

/// Decodes a stream of any precision (2 to 16 bits: JPEG Lossless, 12-bit JPEG Extended) into
/// 8-bit RGB: a sample `v` of a stream with more than 8 bits becomes `v >> (bits - 8)` (at most
/// 255), `bits` being the smaller of `stored` and the stream precision. 8-bit DCT streams take
/// the usual path. `declared` as for [`decode`].
pub(crate) fn decode_deep(
    env: Env<'_>,
    data: &[u8],
    coding: Coding,
    stored: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    with_stream(data, None, |s| {
        decode_deep_stream(env, s, coding, stored, declared)
    })
}

fn decode_deep_stream(
    env: Env<'_>,
    s: &[u8],
    coding: Coding,
    stored: u32,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    let h = parse_header(s)?.ok_or_else(|| decode_err(CodecName::Jpeg, "JPEG: no scan"))?;
    let (marker, precision) = (s[h.sof + 1], s[h.sof + 4]);
    if matches!(marker, 0xc0..=0xc2) && precision == 8 {
        return decode_stream(env, s, coding, declared);
    }
    rust::decode_deep(env, s, coding, stored, declared)
}

/// A complete stream; `coding` and `declared` as for [`decode`].
pub(crate) fn decode_stream(
    env: Env<'_>,
    stream: &[u8],
    coding: Coding,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    decode_scaled(env, stream, 1, coding, declared)
}

/// Decodes at 1/`denom` scale (1, 2, 4 or 8); output sizes round up like libjpeg's. `declared`
/// is the full-resolution frame size, `coding` as for [`decode`].
pub(crate) fn decode_scaled(
    env: Env<'_>,
    stream: &[u8],
    denom: u32,
    coding: Coding,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    rust::decode_scaled(env, stream, denom, coding, declared)
}

/// [`decode_scaled`] of `region` (in the scaled frame's pixels) only: the tile holds the region
/// cut to the frame, each pixel as the whole decode has it, with the frame's size. A stream
/// that does not crop is decoded whole and cut.
pub(crate) fn decode_scaled_region(
    env: Env<'_>,
    stream: &[u8],
    denom: u32,
    coding: Coding,
    region: Rect,
) -> Result<(Tile, (u32, u32))> {
    let cut = |t: Tile| {
        let full = (t.width, t.height);
        (t.crop(env, region), full)
    };
    let (x, y) = (u32::try_from(region.x), u32::try_from(region.y));
    let (Ok(x), Ok(y)) = (x, y) else {
        return Ok(cut(decode_scaled(env, stream, denom, coding, None)?));
    };
    // a failed crop goes to the read, with no whole decode to fall back on (unlike J2K and JPEG
    // XR): lamelle-jpeg's whole and crop decodes are both strict, and its fuzz harness treats
    // "the whole decodes, the crop fails" as a bug
    match rust::decode_scaled_region(env, stream, denom, coding, (x, y, region.w, region.h))? {
        Some(part) => Ok(part),
        None => Ok(cut(decode_scaled(env, stream, denom, coding, None)?)),
    }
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
    fn built(data: &[u8], tables: Option<&[u8]>) -> Vec<u8> {
        let mut got = Vec::new();
        let r = with_stream(data, tables, |s| {
            got = s.to_vec();
            Err(decode_err(CodecName::Jpeg, "stop"))
        });
        assert!(r.is_err());
        got
    }

    #[rstest::rstest]
    #[case::bare(&[0xff, 0xd8, 1, 2], None, &[0xff, 0xd8, 1, 2])]
    #[case::no_soi(&[1, 2], None, &[0xff, 0xd8, 1, 2])]
    #[case::empty(&[], None, &[0xff, 0xd8])]
    #[case::tables(&[0xff, 0xd8, 9], Some(&[0xff, 0xd8, 5, 6, 0xff, 0xd9][..]), &[0xff, 0xd8, 5, 6, 9])]
    #[case::tables_without_soi_eoi(&[9], Some(&[5, 6][..]), &[0xff, 0xd8, 5, 6, 9])]
    #[case::tables_soi_eoi_only(&[9], Some(&[0xff, 0xd8, 0xff, 0xd9][..]), &[0xff, 0xd8, 9])]
    #[case::nothing_after_the_eoi(&[9], Some(&[0xff, 0xd9, 5][..]), &[0xff, 0xd8, 9])]
    #[case::padded_tables(&[9], Some(&[0xff, 0xd8, 0xff, 0xdb, 0, 3, 7, 0xff, 0xd9, 0][..]), &[0xff, 0xd8, 0xff, 0xdb, 0, 3, 7, 9])]
    #[case::eoi_bytes_in_a_segment(&[9], Some(&[0xff, 0xdb, 0, 4, 0xff, 0xd9, 0xff, 0xd9][..]), &[0xff, 0xd8, 0xff, 0xdb, 0, 4, 0xff, 0xd9, 9])]
    #[case::segment_past_the_end(&[9], Some(&[0xff, 0xdb, 0, 9, 7][..]), &[0xff, 0xd8, 0xff, 0xdb, 0, 9, 7, 9])]
    #[case::only_one_soi_stripped(&[0xff, 0xd8, 0xff, 0xd8, 9], None, &[0xff, 0xd8, 0xff, 0xd8, 9])]
    fn streams_are_soi_tables_then_data(
        #[case] data: &[u8],
        #[case] tables: Option<&[u8]>,
        #[case] want: &[u8],
    ) {
        assert_eq!(built(data, tables), want);
        // a reused scratch buffer: the next stream holds nothing of this one
        assert_eq!(built(&[3], None), [0xff, 0xd8, 3]);
    }
}

/// Decodes of real streams: the JPEG tiles of the test kit (`data/codec/`) and its macro image.
#[cfg(test)]
mod decode_tests {
    use super::{super::header::parse_header, *};
    use crate::codecs::env::{TestEnv, TestTile};

    fn decode(
        data: &[u8],
        tables: Option<&[u8]>,
        coding: Coding,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode(t.env(), data, tables, coding, declared).map(TestTile::from)
    }

    fn decode_reduced(
        data: &[u8],
        tables: Option<&[u8]>,
        coding: Coding,
        shift: u32,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode_reduced(t.env(), data, tables, coding, shift, declared).map(TestTile::from)
    }

    fn decode_deep(
        data: &[u8],
        coding: Coding,
        stored: u32,
        declared: Option<(u32, u32)>,
    ) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode_deep(t.env(), data, coding, stored, declared).map(TestTile::from)
    }

    fn decode_stream(stream: &[u8], declared: Option<(u32, u32)>) -> Result<TestTile> {
        decode_scaled(stream, 1, declared)
    }

    fn decode_scaled(stream: &[u8], denom: u32, declared: Option<(u32, u32)>) -> Result<TestTile> {
        let t = TestEnv::new();
        super::decode_scaled(t.env(), stream, denom, Coding::Auto, declared).map(TestTile::from)
    }

    fn box_downscale(t: &TestTile, d: u32) -> TestTile {
        let t = Tile::vec(t.width, t.height, t.data.clone());
        super::box_downscale(&t, d).into()
    }

    /// The first record of a test kit tile file: a 4-byte little-endian length, then the tile.
    fn first_tile(records: &[u8]) -> Vec<u8> {
        let len = u32::from_le_bytes(records[..4].try_into().unwrap()) as usize;
        records[4..4 + len].to_vec()
    }

    /// The first 64 x 64 tile of the test kit's JPEG tiles of 4:4:4 (quality 90), and the
    /// pixels it was coded from: (x * 255 / 160, y * 255 / 100, a checkerboard of 8 x 8
    /// squares, 64 or 192).
    fn jpeg444() -> (Vec<u8>, Vec<u8>) {
        let px: Vec<u8> = (0..64 * 64)
            .flat_map(|i| {
                let (x, y) = (i % 64, i / 64);
                [
                    (x * 255 / 160) as u8,
                    (y * 255 / 100) as u8,
                    (64 + 128 * ((x / 8 + y / 8) % 2)) as u8,
                ]
            })
            .collect();
        let j = first_tile(include_bytes!(
            "../../../../lamelle-testkit/data/codec/jpeg444.bin"
        ));
        (j, px)
    }

    /// The same tiles in YCbCr 4:2:0.
    fn jpeg420() -> Vec<u8> {
        first_tile(include_bytes!(
            "../../../../lamelle-testkit/data/codec/jpeg420.bin"
        ))
    }

    /// A stream declaring 60000 x 60000 pixels in its frame header is refused before anything
    /// is allocated for it.
    #[test]
    fn huge_frames_are_refused_before_decoding() {
        let (mut j, _) = jpeg444();
        let sof = (0..j.len() - 1)
            .find(|&i| j[i] == 0xff && j[i + 1] == 0xc0)
            .unwrap();
        // SOF0: FF C0, length, precision, height, width
        j[sof + 5..sof + 9].copy_from_slice(&[0xea, 0x60, 0xea, 0x60]);
        let e = decode_stream(&j, None).err().unwrap().to_string();
        assert!(e.contains("60000x60000"), "{e}");
    }

    /// A frame larger, on either side, than the size its container declares is refused before
    /// decoding, at any scale and through every entry point, the error naming both sizes; the
    /// declared size or no declared size decodes as before.
    #[test]
    fn frames_larger_than_declared_are_refused() {
        let (j, _) = jpeg444();
        let want = "corrupt file: JPEG frame 64x64 larger than the";
        for declared in [(63, 64), (64, 63), (24, 16)] {
            let (dw, dh) = declared;
            let both = format!("{want} {dw}x{dh} declared");
            let d = Some(declared);
            let errs = [
                decode_stream(&j, d).err(),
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
        for declared in [(64, 64), (65, 64), (512, 512)] {
            let d = Some(declared);
            assert_eq!(decode_stream(&j, d).unwrap().data, full.data);
            assert_eq!(decode(&j, None, Coding::Auto, d).unwrap().data, full.data);
            let t = decode_reduced(&j, None, Coding::Auto, 1, d).unwrap();
            assert_eq!((t.width, t.height), (32, 32));
        }
    }

    #[test]
    fn decodes_full_and_scaled() {
        let (j, px) = jpeg444();
        let t = decode_stream(&j, None).unwrap();
        assert_eq!((t.width, t.height), (64, 64));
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
        for (d, size) in [(2, (32, 32)), (4, (16, 16)), (8, (8, 8))] {
            let t = decode_scaled(&j, d, None).unwrap();
            assert_eq!((t.width, t.height), size, "1/{d}");
        }
    }

    #[test]
    fn reduced_decodes_average_the_full_one() {
        let (j, _) = jpeg444();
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
        assert_eq!((t.width, t.height), (8, 8));
        // a stream that does not decode fails at any scale
        assert!(decode_reduced(&j[..j.len() / 3], None, Coding::Auto, 2, None).is_err());
    }

    #[test]
    fn header_of_a_real_stream() {
        let (j, _) = jpeg444();
        let h = parse_header(&j).unwrap().expect("complete header");
        // 4:4:4: one 8x8 block an MCU
        assert_eq!(
            (h.width, h.height, h.restart_interval, h.mcu_w, h.mcu_h),
            (64, 64, 0, 8, 8)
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

    /// A stream whose EOI is cut or followed by padding gives the intact stream's pixels.
    #[rstest::rstest]
    #[case::no_eoi(2, &[])]
    #[case::zero_padding_after_eoi(0, &[0; 16])]
    #[case::ff_padding_after_eoi(0, &[0xff; 3])]
    fn stream_ends_decode_like_the_intact_stream(#[case] cut: usize, #[case] pad: &[u8]) {
        let (j, _) = jpeg444();
        assert_eq!(&j[j.len() - 2..], [0xff, 0xd9]);
        let intact = decode_stream(&j, None).unwrap();
        let mut k = j[..j.len() - cut].to_vec();
        k.extend_from_slice(pad);
        let got = decode_stream(&k, None).unwrap();
        assert!(
            got.data == intact.data,
            "pixels differ from the intact stream"
        );
    }

    /// A frame header of height 0 (DNL, which the decoder does not read) or width 0 is a clean
    /// decode error, at any scale.
    #[rstest::rstest]
    #[case::height_0(0, 64)]
    #[case::width_0(48, 0)]
    #[case::both_0(0, 0)]
    fn empty_frames_are_errors(#[case] h: u16, #[case] w: u16) {
        let (mut j, _) = jpeg444();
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
                other => panic!("1/{d}: {:?}", other.map(|t| (t.width, t.height))),
            }
        }
    }

    /// A stream cut inside its scan is an error: lamelle-jpeg in strict mode refuses it.
    #[test]
    fn streams_cut_mid_scan_are_errors() {
        let (j, _) = jpeg444();
        let scan = parse_header(&j).unwrap().unwrap().len;
        let k = &j[..scan + (j.len() - 2 - scan) / 2];
        for d in [1, 2, 8] {
            match decode_scaled(k, d, None) {
                Err(Error::Decode {
                    codec: CodecName::Jpeg,
                    ..
                }) => {}
                other => panic!("1/{d}: {:?}", other.map(|t| (t.width, t.height))),
            }
        }
    }

    /// Fuzz input (target `jpeg`): 2 KiB declaring a 40417 x 2064 frame whose scan ends early.
    /// A lenient decoder fills what the stream lacks and decodes the whole frame (seconds); it
    /// is refused.
    #[test]
    #[cfg_attr(miri, ignore = "frames of millions of pixels: too slow under Miri")]
    fn short_stream_of_a_large_frame_is_refused() {
        // the first byte is the target's mode: 1, Coding::Rgb, whole stream
        let j = &include_bytes!("../../../fuzz/regressions/jpeg/short-wide-frame")[1..];
        assert!(decode_stream(j, None).is_err());
        assert!(decode(j, None, Coding::Rgb, None).is_err());
    }

    /// Fuzz inputs (target `jpeg`): SOF0 frames of 47 to 101 million pixels whose scan holds a
    /// few hundred bytes, then an EOI. They are refused where the data ends, not decoded as
    /// zeros. What time it takes is lamelle-jpeg's output buffer, zeroed before it decodes (up
    /// to 270 MB here). That takes a second in a debug build, and up to 21 s under
    /// AddressSanitizer, so the bound is 5 s, or 60 s under AddressSanitizer.
    #[rstest::rstest]
    #[case::frame_4151x11316(&include_bytes!("../../../fuzz/regressions/jpeg/eoi-mid-scan-4151x11316")[..])]
    #[case::frame_24600x4112(&include_bytes!("../../../fuzz/regressions/jpeg/eoi-mid-scan-24600x4112")[..])]
    #[case::frame_61384x1480(&include_bytes!("../../../fuzz/regressions/jpeg/eoi-mid-scan-61384x1480")[..])]
    fn scans_too_short_for_their_blocks_are_refused(#[case] input: &[u8]) {
        // frames of millions of pixels: too slow under Miri (an `ignore` above `rstest` lands
        // on its original function, not on the generated cases)
        if cfg!(miri) {
            return;
        }
        // the first byte is the target's mode
        let j = &input[1..];
        let t = std::time::Instant::now();
        let e = decode_stream(j, None).err().unwrap();
        assert!(
            t.elapsed() < std::time::Duration::from_secs(if cfg!(lamelle_asan) { 60 } else { 5 }),
            "refused at once"
        );
        assert!(e.to_string().contains("scan data ends early"), "{e}");
    }

    /// A scan cut to a few bytes then ended by an EOI: refused, not decoded with zeros after the
    /// cut, in 4:4:4 and 4:2:0. The intact streams pass.
    #[test]
    fn scans_cut_before_an_eoi_are_refused() {
        for j in [jpeg444().0, jpeg420()] {
            assert!(decode_stream(&j, None).is_ok());
            let scan = parse_header(&j).unwrap().unwrap().len;
            let cut = [&j[..scan + 16], &[0xff, 0xd9][..]].concat();
            match decode_stream(&cut, None) {
                Err(e) => assert!(e.to_string().contains("scan data ends early"), "{e}"),
                Ok(t) => panic!("{}x{}", t.width, t.height),
            }
        }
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

    /// On one thread: a small stream, streams failing before and inside the decoder's header
    /// (a frame header and no scan; a frame header of 0 components), then a larger stream: the
    /// failures are errors, the larger stream decodes whole, to the pixels a fresh thread
    /// gives. A decoder that kept state across streams once sized a buffer from a failed
    /// stream and wrote the next one past it (fuzz target `bundle`, a DICOM series).
    #[test]
    fn a_failed_stream_does_not_size_the_next_one() {
        // 24 x 16, then 64 x 64
        let small = lamelle_testkit::slides::MACRO_JPEG.to_vec();
        let (large, _) = jpeg444();
        let no_scan = without_scan(&small);
        // a frame header of 0 components in a segment of 3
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
        assert_eq!(want.len(), 64 * 64 * 3);
        std::thread::spawn(move || {
            for bad in [&no_scan, &bad_sof] {
                for d in [1, 2] {
                    let t = decode_scaled(&small, d, None).unwrap();
                    assert_eq!((t.width, t.height), (24 / d, 16 / d));
                    assert!(decode_scaled(bad, d, None).is_err(), "1/{d}");
                    assert!(decode_deep(bad, Coding::Auto, 8, None).is_err());
                    let t = decode_scaled(&large, d, None).unwrap();
                    assert_eq!((t.width, t.height), (64 / d, 64 / d), "1/{d}");
                    assert_eq!(t.data.len(), (64 / d * 64 / d * 3) as usize);
                    if d == 1 {
                        assert!(t.data[..] == want[..], "pixels of a fresh thread");
                    }
                }
            }
        })
        .join()
        .unwrap();
    }

    /// A frame header without a scan, or a header cut short, is refused.
    #[test]
    fn frames_without_a_scan_are_refused() {
        let (j, _) = jpeg444();
        match decode_stream(&without_scan(&j), None) {
            Err(Error::Decode {
                codec: CodecName::Jpeg,
                ..
            }) => {}
            other => panic!("{:?}", other.map(|t| (t.width, t.height))),
        }
        assert!(decode_stream(&j[..20], None).is_err());
    }

    /// A part of a decode holds the pixels the whole decode has there, whatever the stream's
    /// sampling (4:4:4, 4:2:0, grey), the scale or the part's place (its left edge is widened
    /// to a whole iMCU inside the decoder), with the frame's size; a part past the frame is the
    /// part of it inside.
    #[test]
    fn a_region_is_the_whole_decodes_pixels() {
        let t = TestEnv::new();
        let (j444, _) = jpeg444();
        // a grey MCU of its own in each 8 x 8 square
        let grey = lamelle_testkit::restart::grey_jpeg(72, 40, |x, y| (x * 29 + y * 53) as u8);
        for (name, j) in [("444", j444), ("420", jpeg420()), ("grey", grey)] {
            for denom in [1, 2, 4, 8] {
                let whole = decode_scaled(&j, denom, None).unwrap();
                for (x, y, w, h) in [
                    (0, 0, 5, 5),
                    (3, 7, 9, 4),
                    (17, 1, 1, 30),
                    (9, 9, 100, 100),
                    (0, 0, whole.width, whole.height),
                    (whole.width - 1, whole.height - 1, 1, 1),
                ] {
                    let r = Rect::new(i64::from(x), i64::from(y), w, h);
                    let (part, full) =
                        decode_scaled_region(t.env(), &j, denom, Coding::Auto, r).unwrap();
                    let (cx, cy) = (x.min(whole.width), y.min(whole.height));
                    let (cw, ch) = (w.min(whole.width - cx), h.min(whole.height - cy));
                    let case = format!("{name} 1/{denom} {r:?}");
                    assert_eq!(full, (whole.width, whole.height), "{case}");
                    assert_eq!((part.width, part.height), (cw, ch), "{case}");
                    let mut want = Vec::new();
                    for row in cy..cy + ch {
                        let at = (row * whole.width + cx) as usize * 3;
                        want.extend_from_slice(&whole.data[at..at + cw as usize * 3]);
                    }
                    assert!(part.data[..] == want[..], "{case}: pixels differ");
                }
            }
        }
    }

    /// `j` with `marker` as its only segment on colour: its JFIF segment replaced.
    fn with_color_marker(j: &[u8], marker: &[u8]) -> Vec<u8> {
        assert_eq!(&j[2..4], [0xff, 0xe0], "a JFIF segment after SOI");
        let len = usize::from(u16::from_be_bytes([j[4], j[5]]));
        [&j[..2], marker, &j[4 + len..]].concat()
    }

    /// An Adobe APP14 segment of colour `transform`.
    fn adobe(transform: u8) -> Vec<u8> {
        let mut m = vec![0xff, 0xee, 0, 14];
        m.extend_from_slice(b"Adobe");
        m.extend_from_slice(&[0, 0x64, 0, 0, 0, 0, transform]);
        m
    }

    /// What the container says the components are decides, whatever the stream's markers say:
    /// whole, reduced, as a region, as a stream of any precision and with shared tables. Without
    /// it ([`Coding::Auto`]) the markers decide.
    #[rstest::rstest]
    #[case::rgb_no_marker(Coding::Rgb, &[], 0)]
    #[case::rgb_jfif(Coding::Rgb, JFIF, 0)]
    #[case::rgb_adobe_ycbcr(Coding::Rgb, &adobe(1), 0)]
    #[case::rgb_jfif_adobe_ycbcr(Coding::Rgb, &[JFIF, &adobe(1)].concat(), 0)]
    #[case::ycbcr_no_marker(Coding::YCbCr, &[], 1)]
    #[case::ycbcr_adobe_rgb(Coding::YCbCr, &adobe(0), 1)]
    #[case::auto_jfif(Coding::Auto, JFIF, 1)]
    #[case::auto_adobe_rgb(Coding::Auto, &adobe(0), 0)]
    #[case::auto_adobe_ycbcr(Coding::Auto, &adobe(1), 1)]
    fn the_coding_decides_over_the_markers(
        #[case] coding: Coding,
        #[case] marker: &[u8],
        #[case] transform: u8,
        #[values(false, true)] subsampled: bool,
    ) {
        let t = TestEnv::new();
        let j = if subsampled { jpeg420() } else { jpeg444().0 };
        let s = with_color_marker(&j, marker);
        // the same scan under the one marker that says what `transform` does
        let plain = with_color_marker(&j, &adobe(transform));
        let other = with_color_marker(&j, &adobe(1 - transform));
        assert!(
            decode_stream(&plain, None).unwrap().data != decode_stream(&other, None).unwrap().data
        );
        for shift in 0..=3 {
            let denom = 1 << shift;
            let want = decode_scaled(&plain, denom, None).unwrap();
            let got = decode_reduced(&s, None, coding, shift, None).unwrap();
            assert!(got.data == want.data, "1/{denom}");
            let (w, h) = (want.width - 3, want.height - 2);
            let r = Rect::new(3, 2, w, h);
            let (part, _) = decode_scaled_region(t.env(), &s, denom, coding, r).unwrap();
            let (want, _) = decode_scaled_region(t.env(), &plain, denom, Coding::Auto, r).unwrap();
            assert_eq!((part.width, part.height), (w, h));
            assert!(part.data[..] == want.data[..], "region at 1/{denom}");
        }
        let want = decode_stream(&plain, None).unwrap();
        assert!(decode(&s, None, coding, None).unwrap().data == want.data);
        assert!(decode_deep(&s, coding, 8, None).unwrap().data == want.data);
        // the marker in the shared tables, then in the tile
        let bare = with_color_marker(&j, &[]);
        let tables = [&[0xff, 0xd8], marker, &[0xff, 0xd9]].concat();
        let split = decode(&bare[2..], Some(&tables), coding, None).unwrap();
        assert!(split.data == want.data, "marker in the tables");
        let padded = [&tables[..], &[0]].concat();
        let split = decode(&bare[2..], Some(&padded), coding, None).unwrap();
        assert!(
            split.data == want.data,
            "a byte after the EOI of the tables"
        );
        let split = decode(&s, Some(&[0xff, 0xd8, 0xff, 0xd9]), coding, None).unwrap();
        assert!(split.data == want.data, "marker in the tile");
    }

    /// The JFIF segment of version 1.1, density 1 x 1, without a thumbnail.
    const JFIF: &[u8] = &[
        0xff, 0xe0, 0, 16, b'J', b'F', b'I', b'F', 0, 1, 1, 0, 0, 1, 0, 1, 0, 0,
    ];

    /// A stream of one component is grey whatever its container says of its components.
    #[rstest::rstest]
    #[case::rgb(Coding::Rgb)]
    #[case::ycbcr(Coding::YCbCr)]
    fn grey_streams_stay_grey(#[case] coding: Coding) {
        // 8 x 8 pixels of grey 160: a quantization of 1, one DC code (category 9, of value
        // 256) and one AC code (end of block)
        let quantization = [&[0xff, 0xdb, 0, 67, 0][..], &[1; 64]].concat();
        let frame = [0xff, 0xc0, 0, 11, 8, 0, 8, 0, 8, 1, 1, 0x11, 0];
        let code = |class: u8, symbol: u8| {
            let mut t = vec![0xff, 0xc4, 0, 20, class, 1];
            t.extend_from_slice(&[0; 15]);
            t.push(symbol);
            t
        };
        // the bits 0, 1 0000 0000, 0, padded with ones
        let scan = [0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, 0x40, 0x1f, 0xff, 0xd9];
        let j = [
            &[0xff, 0xd8][..],
            &quantization,
            &frame,
            &code(0x00, 9),
            &code(0x10, 0),
            &scan,
        ]
        .concat();
        assert_eq!(decode(&j, None, coding, None).unwrap().data, [160; 192]);
        assert_eq!(decode_deep(&j, coding, 8, None).unwrap().data, [160; 192]);
    }
}
