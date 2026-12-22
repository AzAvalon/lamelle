//! One NGR image of a VMU slide: a 28-byte header, then 16-bit RGB samples stored in vertical
//! columns. As in OpenSlide, a tile is one column wide and 64 rows high (the last row of tiles
//! shorter), and a sample becomes 8 bits by dropping its low 4 bits and keeping the next 8.

use crate::{
    core::{
        error::{CorruptKind, Result, bail, corrupt},
        geom::{Extent, Grid, Point, Size},
        limits::Limits,
        source::BlobId,
    },
    formats::OpenCtx,
};

/// Rows per tile (OpenSlide's `NGR_TILE_HEIGHT`).
pub(super) const TILE_HEIGHT: u32 = 64;
/// Bytes per pixel: R, G, B as little-endian u16.
const PIXEL: u64 = 6;
/// The header up to the data offset: magic, 2 bytes, width, height, column width, 8 bytes, data
/// offset.
const HEADER: usize = 28;
/// Largest stored tile read at once (a column 174,762 pixels wide), within
/// [`Limits::tile_bytes`](crate::Limits::tile_bytes) too; wider columns are refused.
const MAX_NGR_TILE_BYTES: u64 = 64 << 20;

pub(super) struct Ngr {
    pub(super) blob: BlobId,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) column_width: u32,
    /// Offset of the first sample.
    data: u64,
}

impl Ngr {
    /// Parses and checks the header of `blob` (`name`); the samples must fit in the file.
    pub(super) async fn open(
        cx: &OpenCtx<'_>,
        blob: BlobId,
        name: String,
        limits: &Limits,
    ) -> Result<Ngr> {
        let len = cx.blob(blob)?.len();
        let h = cx.read(blob, 0..len.min(HEADER as u64)).await?;
        Ngr::parse(blob, name, len, &h, limits)
    }

    /// The image of `blob` (`name`, `len` bytes) from its first bytes `h`.
    fn parse(blob: BlobId, name: String, len: u64, h: &[u8], limits: &Limits) -> Result<Ngr> {
        if !h.starts_with(b"GN") {
            bail!(Unrecognised, "VMU: bad magic on NGR file {name}");
        }
        // the last field ends the header
        let (Some(w), Some(ht), Some(cw), Some(data)) =
            (le_i32(h, 4), le_i32(h, 8), le_i32(h, 12), le_i32(h, 24))
        else {
            bail!(Truncated, "VMU: NGR header of {name} truncated");
        };
        let positive = |v: i32| u32::try_from(v).ok().filter(|&v| v > 0);
        let (Some(w), Some(ht), Some(cw), Some(data)) =
            (positive(w), positive(ht), positive(cw), positive(data))
        else {
            bail!(
                OutOfRange,
                "VMU: NGR {name} header: width {w}, height {ht}, column width {cw}, data at {data}"
            );
        };
        // OpenSlide's check: no partial column
        if !w.is_multiple_of(cw) {
            bail!(
                Inconsistent,
                "VMU: width {w} not a multiple of column width {cw}"
            );
        }
        let data = u64::from(data);
        if u64::from(cw) * u64::from(TILE_HEIGHT) * PIXEL
            > MAX_NGR_TILE_BYTES.min(limits.tile_bytes.as_bytes())
        {
            bail!(Other, "VMU: column width {cw} too large");
        }
        // below 2^31 * 2^31 * 6 + 2^31: no overflow in u64 (checked anyway)
        let end = u64::from(w)
            .checked_mul(u64::from(ht))
            .and_then(|n| n.checked_mul(PIXEL))
            .and_then(|n| n.checked_add(data))
            .ok_or_else(|| corrupt(CorruptKind::OutOfRange, "VMU: NGR size overflows"))?;
        if end > len {
            bail!(
                Truncated,
                "VMU: NGR {name} is {len} bytes, its {w}x{ht} samples end at {end}"
            );
        }
        Ok(Ngr {
            blob,
            width: w,
            height: ht,
            column_width: cw,
            data,
        })
    }

    /// Tiles one column wide and 64 rows high, the last row of tiles shorter.
    pub(super) fn grid(&self) -> Grid {
        Grid {
            extent: Extent {
                w: u64::from(self.width),
                h: u64::from(self.height),
            },
            tile: Size {
                w: self.column_width,
                h: TILE_HEIGHT,
            },
            origin: Point::default(),
            clipped_edge: true,
        }
    }

    /// Rows of tile row `row` (64, fewer for the last).
    pub(super) fn tile_rows(&self, row: u64) -> u32 {
        let left =
            u64::from(self.height).saturating_sub(row.saturating_mul(u64::from(TILE_HEIGHT)));
        // at most TILE_HEIGHT
        u32::try_from(left.min(u64::from(TILE_HEIGHT))).unwrap_or(TILE_HEIGHT)
    }

    /// File range (offset, length) of tile (col, row): column `col` holds `height` rows of
    /// `column_width` pixels, top to bottom. Within the file for a tile of the grid:
    /// [`Ngr::open`] checked the end; past the grid, saturated (and refused by the read).
    pub(super) fn tile_range(&self, col: u64, row: u64) -> (u64, u64) {
        let line = u64::from(self.column_width) * PIXEL;
        let offset = self
            .data
            .saturating_add(
                col.saturating_mul(u64::from(self.height))
                    .saturating_mul(line),
            )
            .saturating_add(
                row.saturating_mul(u64::from(TILE_HEIGHT))
                    .saturating_mul(line),
            );
        (offset, u64::from(self.tile_rows(row)) * line)
    }
}

/// Little-endian `i32` at `at`.
fn le_i32(b: &[u8], at: usize) -> Option<i32> {
    let v = b.get(at..at.checked_add(4)?)?;
    Some(i32::from_le_bytes([v[0], v[1], v[2], v[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(w: i32, h: i32, cw: i32, data: i32) -> Vec<u8> {
        let mut b = b"GN\0\0".to_vec();
        for v in [w, h, cw] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&[0; 8]);
        b.extend_from_slice(&data.to_le_bytes());
        b
    }

    /// The image of a file of `len` bytes starting with `h`, named `memory`.
    fn open(h: &[u8], len: usize) -> Result<Ngr> {
        Ngr::parse(BlobId(0), "memory".into(), len as u64, h, &Limits::DEFAULT)
    }

    #[test]
    fn header_checks() {
        let ok =
            |w, h, cw, extra: usize| open(&header(w, h, cw, 32), 32 + (w * h * 6) as usize + extra);
        let n = ok(8, 70, 4, 0).unwrap();
        assert_eq!((n.width, n.height, n.column_width), (8, 70, 4));
        assert_eq!((n.grid().cols(), n.grid().rows()), (2, 2));
        // column 1, tile row 1: after column 0 (70 rows) and 64 rows of column 1, 6 rows left
        assert_eq!(n.tile_range(1, 1), (32 + 70 * 24 + 64 * 24, 6 * 24));
        assert_eq!(
            ok(9, 70, 4, 0).err().unwrap().to_string(),
            "corrupt file: VMU: width 9 not a multiple of column width 4"
        );
        assert_eq!(
            ok(8, 70, 0, 0).err().unwrap().to_string(),
            "corrupt file: VMU: NGR memory header: width 8, height 70, column width 0, data at 32"
        );
        assert_eq!(
            open(&header(8, 70, 4, 32), 32 + 8 * 70 * 6 - 1)
                .err()
                .unwrap()
                .to_string(),
            "corrupt file: VMU: NGR memory is 3391 bytes, its 8x70 samples end at 3392"
        );
        assert_eq!(
            open(&header(8, 70, 4, 32)[..20], 20)
                .err()
                .unwrap()
                .to_string(),
            "corrupt file: VMU: NGR header of memory truncated"
        );
        let mut magic = header(8, 70, 4, 32);
        magic[1] = b'X';
        assert_eq!(
            open(&magic, 4096).err().unwrap().to_string(),
            "corrupt file: VMU: bad magic on NGR file memory"
        );
        assert_eq!(
            open(&header(i32::MAX, i32::MAX, 1, i32::MAX), 28)
                .err()
                .unwrap()
                .to_string(),
            "corrupt file: VMU: NGR size overflows"
        );
        assert_eq!(
            open(&header(1 << 20, 1, 1 << 20, 32), 1 << 30)
                .err()
                .unwrap()
                .to_string(),
            "corrupt file: VMU: column width 1048576 too large"
        );
    }

    /// Tiles past the grid saturate instead of wrapping.
    #[test]
    fn tile_ranges_past_the_grid_saturate() {
        let n = open(&header(8, 70, 4, 32), 32 + 8 * 70 * 6).unwrap();
        assert_eq!(n.tile_range(u64::MAX, 0).0, u64::MAX);
        assert_eq!(n.tile_rows(u64::MAX), 0);
    }
}
