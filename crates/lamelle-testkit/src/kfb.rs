//! KFBio KFB files written byte by byte: the fixed header, the tile JPEGs, the macro and label
//! records, the tile index, the thumbnail record. The layout is the one `specs/kfb.md`
//! describes; no real KFB file was used to make it.

use crate::{restart::grey_jpeg, slides::MACRO_JPEG};

/// One tile: the magnification of its level, its position and size in that level's pixels,
/// its JPEG.
#[derive(Clone, Debug, PartialEq)]
pub struct KfbTile {
    pub mag: f32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub jpeg: Vec<u8>,
}

/// A KFB file.
#[derive(Clone, Debug, PartialEq)]
pub struct Kfb {
    pub width: u32,
    pub height: u32,
    pub objective: u32,
    pub mpp: f32,
    pub tile_size: u32,
    /// In index order.
    pub tiles: Vec<KfbTile>,
    pub macro_jpeg: Option<Vec<u8>>,
    pub label: Option<Vec<u8>>,
    pub thumbnail: Option<Vec<u8>>,
    /// Tile offsets stored as their low 32 bits only, not as 64-bit signed values.
    pub wrapped_offsets: bool,
    /// Bytes of zeros between the head and the first tile.
    pub gap: usize,
}

/// Bytes of the fixed header.
pub const KFB_HEADER: usize = 0x60;
/// Bytes of a tile record.
pub const KFB_TILE_RECORD: usize = 64;
/// Bytes of an image record's header.
pub const KFB_IMAGE_RECORD: usize = 52;

/// The scanner's block after the head: one tag, the serial number (tag 29).
const SCAN_TAGS: &[u8] = b"\x01\0\0\0\x1d\0\0\0\x0c\0\0\0KFB-TEST-01\0";

/// The serial number the scanner's block states.
pub const KFB_SERIAL: &str = "KFB-TEST-01";

fn put(b: &mut [u8], at: usize, v: &[u8]) {
    b[at..at + v.len()].copy_from_slice(v);
}

fn u32le(v: usize) -> [u8; 4] {
    u32::try_from(v).unwrap().to_le_bytes()
}

/// An image record of `kind` (2: macro or thumbnail, 3: label) holding `jpeg`.
fn image_record(kind: u8, jpeg: &[u8]) -> Vec<u8> {
    let mut r = vec![0u8; KFB_IMAGE_RECORD];
    put(&mut r, 0, &[0xf1, kind, 0xee, 0xee]);
    // the frame size, from the first SOF0 or SOF2 marker of the JPEG
    let sof = jpeg
        .windows(2)
        .position(|m| m == [0xff, 0xc0] || m == [0xff, 0xc2])
        .unwrap();
    let side = |at: usize| u32::from(u16::from_be_bytes([jpeg[at], jpeg[at + 1]]));
    put(&mut r, 8, &side(sof + 5).to_le_bytes());
    put(&mut r, 12, &side(sof + 7).to_le_bytes());
    put(&mut r, 16, &3u32.to_le_bytes());
    put(&mut r, 20, &u32le(jpeg.len()));
    put(&mut r, 24, &u32le(KFB_IMAGE_RECORD));
    put(&mut r, 48, &[0xff, kind, 0xee, 0xee]);
    r.extend_from_slice(jpeg);
    r
}

impl Kfb {
    /// Offset of the tile index in [`Kfb::bytes`].
    pub fn index_offset(&self) -> usize {
        let images = [&self.macro_jpeg, &self.label]
            .iter()
            .filter_map(|j| j.as_ref())
            .map(|j| KFB_IMAGE_RECORD + j.len())
            .sum::<usize>();
        KFB_HEADER
            + SCAN_TAGS.len()
            + self.gap
            + self.tiles.iter().map(|t| t.jpeg.len()).sum::<usize>()
            + images
    }

    /// The file.
    pub fn bytes(&self) -> Vec<u8> {
        let mut f = vec![0u8; KFB_HEADER];
        f.extend_from_slice(SCAN_TAGS);
        f.resize(f.len() + self.gap, 0);
        let mut offsets = Vec::new();
        for t in &self.tiles {
            offsets.push(f.len());
            f.extend_from_slice(&t.jpeg);
        }
        let record_at = |f: &mut Vec<u8>, kind, jpeg: &Option<Vec<u8>>| {
            jpeg.as_ref().map_or(0, |j| {
                let at = f.len();
                f.extend_from_slice(&image_record(kind, j));
                at
            })
        };
        let macro_at = record_at(&mut f, 2, &self.macro_jpeg);
        let label_at = record_at(&mut f, 3, &self.label);
        let index = f.len();
        assert_eq!(index, self.index_offset());
        for (t, &at) in self.tiles.iter().zip(&offsets) {
            let mut r = vec![0u8; KFB_TILE_RECORD];
            put(&mut r, 0, &[0xf1, 4, 0xee, 0xee]);
            for (k, v) in [t.x, t.y, t.w, t.h].into_iter().enumerate() {
                put(&mut r, 4 + 4 * k, &v.to_le_bytes());
            }
            put(&mut r, 20, &t.mag.to_le_bytes());
            put(&mut r, 32, &u32le(t.jpeg.len()));
            let rel = i64::try_from(at).unwrap() - i64::try_from(index).unwrap();
            if self.wrapped_offsets {
                put(&mut r, 36, &(rel as u32).to_le_bytes());
            } else {
                put(&mut r, 36, &rel.to_le_bytes());
            }
            put(&mut r, 60, &[0xff, 4, 0xee, 0xee]);
            f.extend_from_slice(&r);
        }
        // the thumbnail's offset is the end of the index, with or without a thumbnail
        let thumbnail_at = f.len();
        record_at(&mut f, 2, &self.thumbnail);

        let h = &mut f[..KFB_HEADER];
        put(h, 0, &[0xf1, 1, 0xee, 0xee]);
        put(h, 4, b"KFB\0");
        put(h, 0x0c, &1.7f32.to_le_bytes());
        put(h, 0x10, &u32le(self.tiles.len()));
        put(h, 0x14, &self.height.to_le_bytes());
        put(h, 0x18, &self.width.to_le_bytes());
        put(h, 0x1c, &self.objective.to_le_bytes());
        put(h, 0x20, b"JPEG");
        put(h, 0x28, &95u32.to_le_bytes());
        put(h, 0x2c, &1_700_000_000u32.to_le_bytes());
        put(h, 0x34, &u32le(macro_at));
        put(h, 0x38, &u32le(label_at));
        put(h, 0x3c, &u32le(thumbnail_at));
        put(h, 0x44, &u32le(index));
        put(h, 0x4c, &self.mpp.to_le_bytes());
        put(h, 0x58, &self.tile_size.to_le_bytes());
        put(h, 0x5c, &[0xff, 1, 0xee, 0xee]);
        f
    }
}

/// The grey of the sample's level `level` at level pixel (`x`, `y`): one grey an 8 x 8 block.
pub fn kfb_grey(level: u32, x: u32, y: u32) -> u8 {
    u8::try_from((30 + 40 * level + 9 * (x / 8) + 5 * (y / 8)) % 250).unwrap()
}

/// The magnification of each level of the sample: the last two levels are both 1 x 1.
pub const KFB_MAGS: [f32; 7] = [20.0, 10.0, 5.0, 2.5, 1.25, 0.625, 0.3125];

/// The sample's level 0 cell left out (background): column 1 of row 0.
pub const KFB_MISSING: (u32, u32) = (16, 0);

/// The sample: a 40 x 20 image of 16-pixel tiles at 20x (0.5 µm), cropped at the edges, one
/// tile of level 0 left out; levels of 20 x 10, 10 x 5, 5 x 2, 2 x 1 and two of 1 x 1 (each
/// one tile but level 1's two); a macro, a label and a thumbnail.
pub fn kfb_sample() -> Kfb {
    let sizes = [(40, 20), (20, 10), (10, 5), (5, 2), (2, 1), (1, 1), (1, 1)];
    let mut tiles = Vec::new();
    for (level, (&(lw, lh), &mag)) in sizes.iter().zip(&KFB_MAGS).enumerate() {
        let level = u32::try_from(level).unwrap();
        for y in (0..lh).step_by(16) {
            for x in (0..lw).step_by(16) {
                if level == 0 && (x, y) == KFB_MISSING {
                    continue;
                }
                let (w, h) = (16.min(lw - x), 16.min(lh - y));
                let jpeg = grey_jpeg(w, h, |mx, my| kfb_grey(level, x + 8 * mx, y + 8 * my));
                tiles.push(KfbTile {
                    mag,
                    x,
                    y,
                    w,
                    h,
                    jpeg,
                });
            }
        }
    }
    Kfb {
        width: 40,
        height: 20,
        objective: 20,
        mpp: 0.5,
        tile_size: 16,
        tiles,
        macro_jpeg: Some(MACRO_JPEG.to_vec()),
        label: Some(grey_jpeg(12, 8, |_, _| 90)),
        thumbnail: Some(grey_jpeg(10, 5, |_, _| 160)),
        wrapped_offsets: false,
        gap: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The header points at the records, and each record is framed.
    #[test]
    fn the_sample_is_framed() {
        let k = kfb_sample();
        let f = k.bytes();
        let at = |o: usize| u32::from_le_bytes(f[o..o + 4].try_into().unwrap()) as usize;
        assert_eq!(&f[..8], b"\xf1\x01\xee\xeeKFB\0");
        assert_eq!(at(0x44), k.index_offset());
        assert_eq!(at(0x10), k.tiles.len());
        for (o, kind) in [(0x34, 2), (0x38, 3), (0x3c, 2)] {
            assert_eq!(&f[at(o)..at(o) + 4], &[0xf1, kind, 0xee, 0xee]);
        }
        let last = at(0x44) + (k.tiles.len() - 1) * KFB_TILE_RECORD;
        assert_eq!(&f[last + 60..last + 64], &[0xff, 4, 0xee, 0xee]);
        assert_eq!(
            at(0x3c),
            last + KFB_TILE_RECORD,
            "the thumbnail ends the index"
        );
    }
}
