//! Olympus VSI tiles: JPEG 2000, JPEG or raw RGB, told apart by their first bytes.

use crate::core::{
    error::{CorruptKind, Result, corrupt},
    source::JpegColor,
};

use super::{
    env::{Env, Tile},
    j2k, jpeg,
};

/// The start of a JPEG 2000 codestream: SOC, then SIZ.
const J2K: [u8; 4] = [0xff, 0x4f, 0xff, 0x51];
/// The start of a JP2 file: its signature box.
const JP2: [u8; 8] = [0, 0, 0, 0x0c, b'j', b'P', b' ', b' '];

/// Raw RGB when the stack declares it (`raw`) and `data` is exactly a tile's pixels, which may
/// start with any bytes; else JPEG 2000 and JPEG by their first bytes, then raw RGB with bytes
/// after its pixels. A stream may declare at most `declared`, the level's tile, and decodes to any
/// non-empty size within it.
pub(crate) fn decode(env: Env<'_>, data: &[u8], declared: (u32, u32), raw: bool) -> Result<Tile> {
    let (tile_w, tile_h) = declared;
    let declared = Some(declared);
    // checked: the header's tile size can overflow a 32-bit usize
    let raw_len = (tile_w as usize)
        .checked_mul(tile_h as usize)
        .and_then(|n| n.checked_mul(3));
    let t = if raw && raw_len == Some(data.len()) {
        Tile::new(tile_w, tile_h, env.bufs.pixels_from(data))
    } else if data.starts_with(&J2K) || data.starts_with(&JP2) {
        j2k::decode(env, data, false, 0, declared, None)?.0
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        jpeg::decode(env, data, None, JpegColor::Auto, 0, declared, None)?.0
    } else if raw {
        let n = raw_len
            .filter(|&n| n <= data.len())
            .ok_or_else(|| corrupt(CorruptKind::Truncated, "VSI: short raw tile"))?;
        Tile::new(tile_w, tile_h, env.bufs.pixels_from(&data[..n]))
    } else {
        return Err(corrupt(
            CorruptKind::Unrecognised,
            "VSI: tile of unknown codec",
        ));
    };
    if t.width == 0 || t.height == 0 {
        return Err(corrupt(CorruptKind::Inconsistent, "VSI: empty tile"));
    }
    Ok(t)
}

/// Whether `data` starts like a JPEG 2000 codestream or JP2 file.
pub(crate) fn is_j2k(data: &[u8]) -> bool {
    data.starts_with(&J2K) || data.starts_with(&JP2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codecs::env::TestEnv;

    #[test]
    fn raw_tiles_are_cut_or_refused() {
        let t = TestEnv::new();
        let px: Vec<u8> = (0..30).collect();
        let tile = decode(t.env(), &px, (3, 2), true).unwrap();
        assert_eq!((tile.width, tile.height), (3, 2));
        assert_eq!(tile.data[..], px[..18]);
        let e = decode(t.env(), &px[..17], (3, 2), true).err().unwrap();
        assert_eq!(e.to_string(), "corrupt file: VSI: short raw tile");
        let e = decode(t.env(), &px, (3, 2), false).err().unwrap();
        assert_eq!(e.to_string(), "corrupt file: VSI: tile of unknown codec");
        let e = decode(t.env(), &px, (0, 2), true).err().unwrap();
        assert_eq!(e.to_string(), "corrupt file: VSI: empty tile");
        assert!(decode(t.env(), &px, (u32::MAX, u32::MAX), true).is_err());
    }

    /// Raw pixels may start with any bytes, those of a JPEG or JPEG 2000 stream among them: a
    /// tile declared raw that has exactly its pixels' bytes is raw.
    #[test]
    fn raw_tiles_that_start_like_a_stream_are_raw() {
        let t = TestEnv::new();
        for start in [&[0xff, 0xd8, 0xff][..], &J2K, &JP2] {
            let mut px = vec![7; 18];
            px[..start.len()].copy_from_slice(start);
            let tile = decode(t.env(), &px, (3, 2), true).unwrap();
            assert_eq!((tile.width, tile.height), (3, 2));
            assert_eq!(tile.data[..], px[..]);
        }
    }
}
