//! The images of the reads that differ between two recordings, written as PNG files for a
//! person to look at (under `target/golden-diff/`).
//!
//! A golden file holds hashes, not pixels: the images are read again, from the reader the
//! mismatching recording was replayed on, and from a reference reader when the caller has one.

use std::{
    io,
    path::{Path, PathBuf},
};

use super::{
    json::Value,
    record::{Source, request},
};

/// Most reads of one slide whose images are written: a wrong decoder differs everywhere.
pub const MAX_DIFFS: usize = 16;

/// Writes, under `dir/<slide>/`, the RGB image of every read whose `rgb` differs between
/// `expected` and `actual` (at most [`MAX_DIFFS`]): `<request>.actual.png` from `reader`, the
/// reader `actual` was replayed on, and `<request>.expected.png` from `reference` when there is
/// one. Returns the files written. A read that fails on a reader, or does not return `w * h`
/// RGB pixels, writes no file for that reader.
pub fn write_diffs(
    dir: &Path,
    expected: &Value,
    actual: &Value,
    reader: &dyn Source,
    reference: Option<&dyn Source>,
) -> io::Result<Vec<PathBuf>> {
    let reads = |v: &'_ Value| -> Vec<Value> {
        v.get("reads")
            .and_then(Value::as_array)
            .map(<[Value]>::to_vec)
            .unwrap_or_default()
    };
    let slide: String = expected
        .get("slide")
        .and_then(Value::as_str)
        .unwrap_or("slide")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dir = dir.join(slide);
    let mut written = Vec::new();
    let mut slides = 0;
    for (i, (e, a)) in reads(expected).iter().zip(reads(actual).iter()).enumerate() {
        if e.get("rgb") == a.get("rgb") {
            continue;
        }
        let Ok(r) = request(e) else { continue };
        if slides == MAX_DIFFS {
            break;
        }
        slides += 1;
        let name = format!(
            "read-{i}-level{}-{}x{}-at_{}_{}",
            r.level, r.w, r.h, r.x, r.y
        );
        let sides = [("actual", Some(reader)), ("expected", reference)];
        for (side, source) in sides {
            let Some(source) = source else { continue };
            let Ok(rgb) = source.read(&r, false) else {
                continue;
            };
            let Some(png) = png_rgb(r.w, r.h, &rgb) else {
                continue;
            };
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(format!("{name}.{side}.png"));
            std::fs::write(&path, png)?;
            written.push(path);
        }
    }
    Ok(written)
}

/// `rgb` (`w * h` pixels of 3 bytes, rows packed) as a PNG file, its data stored without
/// compression. `None` when the buffer has another length or the image has no pixel.
pub fn png_rgb(w: u32, h: u32, rgb: &[u8]) -> Option<Vec<u8>> {
    let row = usize::try_from(w).ok()?.checked_mul(3)?;
    let len = row.checked_mul(usize::try_from(h).ok()?)?;
    if len == 0 || rgb.len() != len {
        return None;
    }
    // every row after its filter byte (0: none)
    let mut raw = Vec::with_capacity(len + rgb.len() / row);
    for line in rgb.chunks_exact(row) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    // a zlib stream of stored blocks, at most 65,535 bytes each
    let mut zlib = vec![0x78, 0x01];
    let mut blocks = raw.chunks(0xffff).peekable();
    while let Some(block) = blocks.next() {
        let n = u16::try_from(block.len()).ok()?;
        zlib.push(u8::from(blocks.peek().is_none()));
        zlib.extend_from_slice(&n.to_le_bytes());
        zlib.extend_from_slice(&(!n).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&w.to_be_bytes());
    header.extend_from_slice(&h.to_be_bytes());
    // 8 bits per sample, colour type 2 (RGB), deflate, no filter method, not interlaced
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, *b"IHDR", &header)?;
    chunk(&mut out, *b"IDAT", &zlib)?;
    chunk(&mut out, *b"IEND", &[])?;
    Some(out)
}

/// Appends one PNG chunk: length, type, data, CRC of type and data.
fn chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) -> Option<()> {
    out.extend_from_slice(&u32::try_from(data.len()).ok()?.to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let crc = crc32(crc32(0xffff_ffff, &kind), data) ^ 0xffff_ffff;
    out.extend_from_slice(&crc.to_be_bytes());
    Some(())
}

/// The CRC-32 of PNG (polynomial 0xEDB88320), continued from `crc`, without the final inversion.
fn crc32(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    // 5,552 bytes: the most that cannot overflow a u32 before the modulo
    for block in data.chunks(5552) {
        for &byte in block {
            a += u32::from(byte);
            b += a;
        }
        a %= 65_521;
        b %= 65_521;
    }
    b << 16 | a
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// The pixels of a PNG written by [`png_rgb`], with its size: the chunks' CRCs, the stored
    /// blocks and the Adler-32 are checked on the way.
    pub(crate) fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
        assert_eq!(
            &png[..8],
            &[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']
        );
        let (mut at, mut size, mut zlib, mut ended) = (8, None, Vec::new(), false);
        while at < png.len() {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let kind = &png[at + 4..at + 8];
            let data = &png[at + 8..at + 8 + len];
            let crc = u32::from_be_bytes(png[at + 8 + len..at + 12 + len].try_into().unwrap());
            assert_eq!(crc32(crc32(0xffff_ffff, kind), data) ^ 0xffff_ffff, crc);
            match kind {
                b"IHDR" => {
                    assert_eq!(&data[8..], &[8, 2, 0, 0, 0]);
                    size = Some((
                        u32::from_be_bytes(data[..4].try_into().unwrap()),
                        u32::from_be_bytes(data[4..8].try_into().unwrap()),
                    ));
                }
                b"IDAT" => zlib.extend_from_slice(data),
                b"IEND" => ended = true,
                other => panic!("chunk {other:?}"),
            }
            at += 12 + len;
        }
        assert!(ended);
        let (w, h) = size.unwrap();
        assert_eq!(&zlib[..2], &[0x78, 0x01]);
        let (mut raw, mut at) = (Vec::new(), 2);
        loop {
            let last = zlib[at];
            let n = u16::from_le_bytes([zlib[at + 1], zlib[at + 2]]);
            assert_eq!(!n, u16::from_le_bytes([zlib[at + 3], zlib[at + 4]]));
            raw.extend_from_slice(&zlib[at + 5..at + 5 + usize::from(n)]);
            at += 5 + usize::from(n);
            if last == 1 {
                break;
            }
        }
        assert_eq!(zlib[at..], adler32(&raw).to_be_bytes());
        let row = w as usize * 3;
        let mut rgb = Vec::new();
        for line in raw.chunks_exact(row + 1) {
            assert_eq!(line[0], 0);
            rgb.extend_from_slice(&line[1..]);
        }
        assert_eq!(rgb.len(), row * h as usize);
        (w, h, rgb)
    }

    #[rstest]
    #[case::one_pixel(1, 1)]
    #[case::small(3, 2)]
    // more than one stored block: 300 x 100 pixels are 90,100 bytes with the filter bytes
    #[case::two_blocks(300, 100)]
    fn an_image_survives_the_png(#[case] w: u32, #[case] h: u32) {
        let rgb: Vec<u8> = (0..w * h * 3).map(|i| (i * 7 % 251) as u8).collect();
        let png = png_rgb(w, h, &rgb).unwrap();
        assert_eq!(decode(&png), (w, h, rgb));
    }

    #[rstest]
    #[case::short(2, 2, 11)]
    #[case::long(2, 2, 13)]
    #[case::no_pixel(0, 5, 0)]
    fn a_buffer_of_another_size_is_refused(#[case] w: u32, #[case] h: u32, #[case] len: usize) {
        assert_eq!(png_rgb(w, h, &vec![0; len]), None);
    }

    /// One changed pixel: the reads that cover it get two images, which differ at that pixel
    /// only; the reads that do not cover it get none.
    #[test]
    fn a_mismatch_writes_both_images() {
        use crate::golden::{
            compare, record,
            record::tests::{Fake, header, plain},
            replay,
        };
        let dir = std::env::temp_dir().join(format!("lamelle-golden-diff-{}", std::process::id()));
        let (old, new) = (plain(), Fake { bump: 1, ..plain() });
        let rec = record(&old, &header());
        let other = replay(&new, &rec, &header().build).unwrap();
        let differing = compare(&rec, &other)
            .iter()
            .filter(|m| m.at.ends_with(".rgb"))
            .count();
        assert!(differing > 0);
        let written = write_diffs(&dir, &rec, &other, &new, Some(&old)).unwrap();
        assert_eq!(written.len(), 2 * differing.min(MAX_DIFFS));
        assert!(
            written
                .iter()
                .all(|p| p.starts_with(dir.join("synthetic_fake")))
        );
        for pair in written.as_chunks::<2>().0 {
            let name = |p: &PathBuf| p.file_name().unwrap().to_str().unwrap().to_string();
            assert!(name(&pair[0]).ends_with(".actual.png"), "{pair:?}");
            assert_eq!(
                name(&pair[1]),
                name(&pair[0]).replace(".actual.", ".expected.")
            );
            let (aw, ah, actual) = decode(&std::fs::read(&pair[0]).unwrap());
            let (ew, eh, expected) = decode(&std::fs::read(&pair[1]).unwrap());
            assert_eq!((aw, ah), (ew, eh));
            let differing: Vec<usize> = (0..actual.len())
                .filter(|&i| actual[i] != expected[i])
                .collect();
            // the red sample of the one changed pixel
            assert_eq!(differing.len(), 1, "{pair:?}");
            assert_eq!(differing[0] % 3, 0);
        }
        // without a reference only the reader's images are written; equal recordings write none
        let alone = write_diffs(&dir, &rec, &other, &new, None).unwrap();
        assert_eq!(alone.len(), differing.min(MAX_DIFFS));
        assert_eq!(
            write_diffs(&dir, &rec, &rec, &old, Some(&old)).unwrap(),
            Vec::<PathBuf>::new()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The check values of the two checksums.
    #[test]
    fn checksums() {
        assert_eq!(crc32(0xffff_ffff, b"123456789") ^ 0xffff_ffff, 0xcbf4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    }
}
