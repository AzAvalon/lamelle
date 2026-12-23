//! JPEG headers: the marker segments up to the scan, the frame size patched into a copy, and
//! the markers of entropy-coded data (NDPI and VMS restart segments).

use crate::core::error::{CodecName, Result, decode_err};

/// Marker segments of a stream up to the end of the first SOS segment.
#[derive(Clone, Debug)]
pub(crate) struct Header {
    /// Length of the header: entropy-coded data starts here.
    pub len: usize,
    /// Offset of the SOF marker (`FF Cn`).
    pub sof: usize,
    pub width: u32,
    pub height: u32,
    /// Restart interval in MCUs, 0 without DRI.
    pub restart_interval: u32,
    /// MCU size in pixels.
    pub mcu_w: u32,
    pub mcu_h: u32,
}

/// Parses `SOI ... SOS`. `None` when `b` ends before the scan starts (read more).
pub(crate) fn parse_header(b: &[u8]) -> Result<Option<Header>> {
    if b.len() < 2 || b[..2] != [0xff, 0xd8] {
        return Err(decode_err(CodecName::Jpeg, "JPEG: no SOI"));
    }
    let mut i = 2;
    let (mut sof, mut width, mut height, mut dri) = (None, 0, 0, 0);
    let (mut hmax, mut vmax) = (1u32, 1u32);
    loop {
        // markers may be preceded by any number of FF fill bytes
        while i < b.len() && b[i] == 0xff && b.get(i + 1) == Some(&0xff) {
            i += 1;
        }
        if i + 2 > b.len() {
            return Ok(None);
        }
        if b[i] != 0xff {
            return Err(decode_err(
                CodecName::Jpeg,
                format!("JPEG: expected marker at {i}"),
            ));
        }
        let m = b[i + 1];
        // EOI stands alone and ends the image: what follows is no segment of this one
        if m == 0xd9 {
            return Err(decode_err(CodecName::Jpeg, "JPEG: EOI before the scan"));
        }
        if m == 0xd8 || (0xd0..=0xd7).contains(&m) || m == 0x01 {
            i += 2;
            continue;
        }
        // a segment: marker and 2-byte length
        if i + 4 > b.len() {
            return Ok(None);
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        if len < 2 {
            return Err(decode_err(CodecName::Jpeg, "JPEG: bad segment length"));
        }
        if i + 2 + len > b.len() {
            return Ok(None);
        }
        let p = &b[i + 4..i + 2 + len];
        match m {
            0xc0..=0xcf if !matches!(m, 0xc4 | 0xc8 | 0xcc) => {
                if p.len() < 6 {
                    return Err(decode_err(CodecName::Jpeg, "JPEG: short SOF"));
                }
                sof = Some(i);
                height = u32::from(u16::from_be_bytes([p[1], p[2]]));
                width = u32::from(u16::from_be_bytes([p[3], p[4]]));
                let n = p[5] as usize;
                for c in 0..n.min((p.len() - 6) / 3) {
                    let hv = p[6 + c * 3 + 1];
                    hmax = hmax.max(u32::from(hv >> 4));
                    vmax = vmax.max(u32::from(hv & 15));
                }
            }
            0xdd if p.len() >= 2 => dri = u32::from(u16::from_be_bytes([p[0], p[1]])),
            0xda => {
                let sof = sof.ok_or_else(|| decode_err(CodecName::Jpeg, "JPEG: SOS before SOF"))?;
                let scan_comps = p.first().copied().unwrap_or(1);
                let (mcu_w, mcu_h) = if scan_comps > 1 {
                    (8 * hmax, 8 * vmax)
                } else {
                    (8, 8)
                };
                return Ok(Some(Header {
                    len: i + 2 + len,
                    sof,
                    width,
                    height,
                    restart_interval: dri,
                    mcu_w,
                    mcu_h,
                }));
            }
            _ => {}
        }
        i += 2 + len;
    }
}

/// Writes frame width and height into the SOF segment of a header copy.
pub(crate) fn patch_size(header: &mut [u8], sof: usize, width: u32, height: u32) {
    header[sof + 5..sof + 7].copy_from_slice(&(height.min(65535) as u16).to_be_bytes());
    header[sof + 7..sof + 9].copy_from_slice(&(width.min(65535) as u16).to_be_bytes());
}

/// Most entropy-coded bytes of a restart segment of `w` x `h` pixels: a Huffman-coded 8x8 block
/// of one component takes at most 64 x (16 + 11) bits, 216 bytes (3.4 a sample), doubled by
/// 0xFF stuffing; 32 bytes a pixel covers three components with margin, plus 64 KiB. Scans for
/// restart markers stop once that many bytes pass without one.
pub(crate) fn max_segment_bytes(w: u32, h: u32) -> u64 {
    (u64::from(w) * u64::from(h))
        .saturating_mul(32)
        .saturating_add(64 << 10)
}

/// Positions in `buf` of the restart (RST0-RST7) and EOI marker codes of entropy-coded data:
/// the bytes after a 0xFF (`after_ff`: the byte before `buf` was one). 0xFF bytes are found with
/// `memchr` (a few per thousand in entropy data), not byte by byte.
pub(crate) fn markers(buf: &[u8], after_ff: bool) -> impl Iterator<Item = usize> + '_ {
    let is_marker = |b: u8| (0xd0..=0xd7).contains(&b) || b == 0xd9;
    let first = (after_ff && buf.first().is_some_and(|&b| is_marker(b))).then_some(0);
    first.into_iter().chain(
        memchr::memchr_iter(0xff, buf)
            .map(|p| p + 1)
            .filter(move |&i| buf.get(i).is_some_and(|&b| is_marker(b))),
    )
}

/// Whether the scan of `stream`, a complete JPEG of one scan, has all the restart markers its
/// frame needs. True without a restart interval: there is no marker to count. A decoder of a
/// part passes over the intervals above it by their markers alone, and the markers count to 8
/// only: eight intervals missing there would put other rows in the part.
pub(crate) fn has_its_restarts(stream: &[u8]) -> bool {
    let Ok(Some(h)) = parse_header(stream) else {
        return false;
    };
    if h.restart_interval == 0 {
        return true;
    }
    let mcus = u64::from(h.width.div_ceil(h.mcu_w)) * u64::from(h.height.div_ceil(h.mcu_h));
    let scan = &stream[h.len..];
    let found = markers(scan, false)
        .take_while(|&i| scan[i] != 0xd9)
        .count() as u64;
    found + 1 == mcus.div_ceil(u64::from(h.restart_interval))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::Error;

    /// A marker segment: `FF m`, its length, `payload`.
    fn seg(m: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0xff, m];
        v.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    /// A frame header of marker `m`: 8 bits, `w` x `h`, components `(id, HV)`.
    fn sof(m: u8, w: u16, h: u16, comps: &[(u8, u8)]) -> Vec<u8> {
        let mut p = vec![8];
        p.extend_from_slice(&h.to_be_bytes());
        p.extend_from_slice(&w.to_be_bytes());
        p.push(comps.len() as u8);
        for &(id, hv) in comps {
            p.extend_from_slice(&[id, hv, 0]);
        }
        seg(m, &p)
    }

    /// A scan header of `n` components.
    fn sos(n: u8) -> Vec<u8> {
        let mut p = vec![n];
        for c in 0..n {
            p.extend_from_slice(&[c + 1, 0]);
        }
        p.extend_from_slice(&[0, 63, 0]);
        seg(0xda, &p)
    }

    const YCC_420: &[(u8, u8)] = &[(1, 0x22), (2, 0x11), (3, 0x11)];

    fn stream(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![0xff, 0xd8];
        for p in parts {
            v.extend_from_slice(p);
        }
        v
    }

    /// Complete headers: (width, height, restart interval, MCU width, MCU height), the SOF
    /// offset, and the length up to the end of the SOS segment.
    #[rstest::rstest]
    #[case::ycc_420(stream(&[sof(0xc0, 64, 48, YCC_420), sos(3)]), (64, 48, 0, 16, 16), 2)]
    #[case::ycc_422(stream(&[sof(0xc0, 64, 48, &[(1, 0x21), (2, 0x11), (3, 0x11)]), sos(3)]), (64, 48, 0, 16, 8), 2)]
    #[case::ycc_444(stream(&[sof(0xc1, 9, 7, &[(1, 0x11), (2, 0x11), (3, 0x11)]), sos(3)]), (9, 7, 0, 8, 8), 2)]
    #[case::grey(stream(&[sof(0xc0, 1, 1, &[(1, 0x11)]), sos(1)]), (1, 1, 0, 8, 8), 2)]
    #[case::non_interleaved_scan(stream(&[sof(0xc2, 64, 64, YCC_420), sos(1)]), (64, 64, 0, 8, 8), 2)]
    #[case::sampling_0(stream(&[sof(0xc0, 8, 8, &[(1, 0x00), (2, 0x00), (3, 0x00)]), sos(3)]), (8, 8, 0, 8, 8), 2)]
    #[case::sampling_15x4(stream(&[sof(0xc0, 8, 8, &[(1, 0xf4), (2, 0x11), (3, 0x11)]), sos(3)]), (8, 8, 0, 120, 32), 2)]
    #[case::lossless(stream(&[sof(0xc3, 640, 480, &[(1, 0x11)]), sos(1)]), (640, 480, 0, 8, 8), 2)]
    #[case::sof15(stream(&[sof(0xcf, 3, 5, &[(1, 0x11), (2, 0x11)]), sos(2)]), (3, 5, 0, 8, 8), 2)]
    #[case::largest(stream(&[sof(0xc0, 65535, 65535, YCC_420), sos(3)]), (65535, 65535, 0, 16, 16), 2)]
    #[case::height_0(stream(&[sof(0xc0, 16, 0, YCC_420), sos(3)]), (16, 0, 0, 16, 16), 2)]
    #[case::dri_after_sof(stream(&[sof(0xc0, 16, 16, YCC_420), seg(0xdd, &[0xff, 0xff]), sos(3)]), (16, 16, 65535, 16, 16), 2)]
    #[case::dri_empty_ignored(stream(&[seg(0xdd, &[]), sof(0xc0, 16, 16, YCC_420), sos(3)]), (16, 16, 0, 16, 16), 6)]
    #[case::last_dri_wins(stream(&[seg(0xdd, &[0, 4]), seg(0xdd, &[0, 2]), sof(0xc0, 16, 16, YCC_420), sos(3)]), (16, 16, 2, 16, 16), 14)]
    #[case::fill_bytes(stream(&[vec![0xff, 0xff, 0xff], sof(0xc0, 16, 16, YCC_420), vec![0xff], sos(3)]), (16, 16, 0, 16, 16), 5)]
    #[case::standalone_markers(stream(&[vec![0xff, 0xd0, 0xff, 0x01, 0xff, 0xd8, 0xff, 0xd7], sof(0xc0, 16, 16, YCC_420), sos(3)]), (16, 16, 0, 16, 16), 10)]
    #[case::app_and_tables(stream(&[seg(0xe0, b"JFIF\0\xff\xff"), seg(0xdb, &[0xff; 65]), seg(0xc4, &[0; 17]), sof(0xc0, 16, 8, YCC_420), sos(3)]), (16, 8, 0, 16, 16), 2 + 11 + 69 + 21)]
    #[case::fewer_entries_than_components(stream(&[seg(0xc0, &[8, 0, 8, 0, 8, 3, 1, 0x31, 0]), sos(3)]), (8, 8, 0, 24, 8), 2)]
    #[case::last_sof_wins(stream(&[sof(0xc0, 16, 16, &[(1, 0x22)]), sof(0xc1, 32, 8, &[(1, 0x11), (2, 0x11)]), sos(2)]), (32, 8, 0, 16, 16), 15)]
    #[case::empty_sos(stream(&[sof(0xc0, 16, 16, YCC_420), seg(0xda, &[])]), (16, 16, 0, 8, 8), 2)]
    fn headers_parse(
        #[case] b: Vec<u8>,
        #[case] want: (u32, u32, u32, u32, u32),
        #[case] sof_at: usize,
    ) {
        let h = parse_header(&b).unwrap().expect("a complete header");
        assert_eq!(
            (h.width, h.height, h.restart_interval, h.mcu_w, h.mcu_h),
            want
        );
        assert_eq!(h.sof, sof_at);
        assert_eq!(b[h.sof], 0xff);
        assert_eq!(h.len, b.len(), "the header ends with the SOS segment");
        // and with entropy-coded data after it
        let mut more = b.clone();
        more.extend_from_slice(&[0x12, 0xff, 0x00, 0xff, 0xd9]);
        assert_eq!(parse_header(&more).unwrap().unwrap().len, b.len());
        // cut by one byte or more: read more
        for cut in [1, 2, 3, 4, 5] {
            if cut < b.len() - 2 {
                assert!(
                    parse_header(&b[..b.len() - cut]).unwrap().is_none(),
                    "cut {cut}"
                );
            }
        }
    }

    #[rstest::rstest]
    #[case::empty(&[], "JPEG decode error: JPEG: no SOI")]
    #[case::one_byte(&[0xff], "JPEG decode error: JPEG: no SOI")]
    #[case::eoi_only(&[0xff, 0xd9], "JPEG decode error: JPEG: no SOI")]
    #[case::swapped(&[0xd8, 0xff, 0xff, 0xc0], "JPEG decode error: JPEG: no SOI")]
    #[case::garbage_after_soi(&[0xff, 0xd8, 0, 0, 0, 0], "JPEG decode error: JPEG: expected marker at 2")]
    #[case::garbage_after_segment(&[0xff, 0xd8, 0xff, 0xe0, 0, 2, 0x12, 0xff, 0xc0, 0], "JPEG decode error: JPEG: expected marker at 6")]
    #[case::length_0(&[0xff, 0xd8, 0xff, 0xe0, 0, 0], "JPEG decode error: JPEG: bad segment length")]
    #[case::length_1(&[0xff, 0xd8, 0xff, 0xdb, 0, 1, 0, 0], "JPEG decode error: JPEG: bad segment length")]
    #[case::short_sof(&[0xff, 0xd8, 0xff, 0xc0, 0, 7, 8, 0, 8, 0, 8], "JPEG decode error: JPEG: short SOF")]
    #[case::sos_before_sof(&[0xff, 0xd8, 0xff, 0xda, 0, 2], "JPEG decode error: JPEG: SOS before SOF")]
    #[case::dht_is_no_sof(&[0xff, 0xd8, 0xff, 0xc4, 0, 8, 8, 0, 8, 0, 8, 1, 0xff, 0xda, 0, 2], "JPEG decode error: JPEG: SOS before SOF")]
    #[case::jpg_is_no_sof(&[0xff, 0xd8, 0xff, 0xc8, 0, 8, 8, 0, 8, 0, 8, 1, 0xff, 0xda, 0, 2], "JPEG decode error: JPEG: SOS before SOF")]
    #[case::dac_is_no_sof(&[0xff, 0xd8, 0xff, 0xcc, 0, 8, 8, 0, 8, 0, 8, 1, 0xff, 0xda, 0, 2], "JPEG decode error: JPEG: SOS before SOF")]
    // an EOI before any scan ends the stream: the bytes after it (here the frame and scan of
    // another image) are not taken for this one's
    #[case::eoi_before_the_scan(&stream(&[vec![0xff, 0xd9, 0x00, 0x02], sof(0xc0, 16, 16, YCC_420), sos(3)]), "JPEG decode error: JPEG: EOI before the scan")]
    #[case::eoi_right_after_soi(&[0xff, 0xd8, 0xff, 0xd9], "JPEG decode error: JPEG: EOI before the scan")]
    fn bad_headers_are_errors(#[case] b: &[u8], #[case] want: &str) {
        match parse_header(b) {
            Err(
                e @ Error::Decode {
                    codec: CodecName::Jpeg,
                    ..
                },
            ) => assert_eq!(e.to_string(), want),
            other => panic!("{other:?}"),
        }
    }

    #[rstest::rstest]
    #[case::soi_only(&[0xff, 0xd8])]
    #[case::soi_and_marker(&[0xff, 0xd8, 0xff, 0xc0])]
    #[case::three_bytes_of_segment(&[0xff, 0xd8, 0xff, 0xc0, 0])]
    #[case::segment_past_the_end(&[0xff, 0xd8, 0xff, 0xe0, 0, 10, 1, 2, 3])]
    #[case::fill_bytes_to_the_end(&[0xff, 0xd8, 0xff, 0xff, 0xff, 0xff])]
    #[case::standalone_at_the_end(&[0xff, 0xd8, 0xff, 0xd0])]
    fn short_headers_ask_for_more(#[case] b: &[u8]) {
        assert!(parse_header(b).unwrap().is_none());
    }

    #[rstest::rstest]
    #[case::zero(0, 0, 0, 0)]
    #[case::small(640, 48, 640, 48)]
    #[case::at_u16(65535, 65535, 65535, 65535)]
    #[case::past_u16(65536, 70000, 65535, 65535)]
    #[case::u32_max(u32::MAX, 1, 65535, 1)]
    fn patched_sizes_are_clamped_to_u16(
        #[case] w: u32,
        #[case] h: u32,
        #[case] want_w: u32,
        #[case] want_h: u32,
    ) {
        let mut b = stream(&[seg(0xe0, b"x"), sof(0xc0, 16, 16, YCC_420), sos(3)]);
        let before = b.clone();
        let at = parse_header(&b).unwrap().unwrap().sof;
        patch_size(&mut b, at, w, h);
        let p = parse_header(&b).unwrap().unwrap();
        assert_eq!((p.width, p.height), (want_w, want_h));
        // only the four size bytes change
        let changed: Vec<usize> = (0..b.len()).filter(|&i| b[i] != before[i]).collect();
        assert!(
            changed.iter().all(|&i| (at + 5..at + 9).contains(&i)),
            "{changed:?}"
        );
    }

    #[rstest::rstest]
    #[case::empty(0, 0, 65536)]
    #[case::one_pixel(1, 1, 65568)]
    #[case::mcu(8, 8, 67584)]
    #[case::segment(512, 8, 196_608)]
    #[case::u32_side(u32::MAX, 1, 32 * u64::from(u32::MAX) + 65536)]
    #[case::saturates(u32::MAX, u32::MAX, u64::MAX)]
    fn segment_bounds(#[case] w: u32, #[case] h: u32, #[case] want: u64) {
        assert_eq!(max_segment_bytes(w, h), want);
    }

    #[rstest::rstest]
    #[case::none(&[1, 2, 3], false, &[])]
    #[case::all_ff(&[0xff, 0xff, 0xff], false, &[])]
    #[case::stuffed(&[0xff, 0x00, 0xd0], false, &[])]
    #[case::eoi(&[0xff, 0xd9], false, &[1])]
    #[case::rst0_to_7(&[0xff, 0xd0, 0xff, 0xd1, 0xff, 0xd2, 0xff, 0xd3, 0xff, 0xd4, 0xff, 0xd5, 0xff, 0xd6, 0xff, 0xd7], false, &[1, 3, 5, 7, 9, 11, 13, 15])]
    #[case::not_markers(&[0xff, 0xcf, 0xff, 0xd8, 0xff, 0xda, 0xff, 0x01], false, &[])]
    #[case::ff_at_the_end(&[0, 0xff], false, &[])]
    #[case::after_ff_rst(&[0xd3], true, &[0])]
    #[case::after_ff_eoi_then_rst(&[0xd9, 0xff, 0xd0], true, &[0, 2])]
    #[case::after_ff_ff(&[0xff, 0xd9], true, &[1])]
    #[case::after_ff_stuffed(&[0x00, 0xd0], true, &[])]
    #[case::after_ff_empty(&[], true, &[])]
    #[case::not_after_ff(&[0xd1, 5], false, &[])]
    fn marker_positions(#[case] b: &[u8], #[case] after_ff: bool, #[case] want: &[usize]) {
        assert_eq!(markers(b, after_ff).collect::<Vec<_>>(), want);
    }
}
