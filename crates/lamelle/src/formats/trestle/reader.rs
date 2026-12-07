//! Where Trestle tiles show: tiles placed every `tile - overlap` pixels, each cut to the part no
//! tile below or to the right covers. The cut tiles are the items of a placed level.

use crate::core::{
    geom::{Point, Rect, Size},
    source::Placed,
};

/// Where tile `i` of `n` shows along one axis: (level start, length), the length cut at the
/// level's end `end`. Along one axis, tile `i` starts at `i * (size - overlap)`. OpenSlide paints
/// the tiles of a region bottom-right first, with the SATURATE operator: a pixel painted stays,
/// so where two tiles overlap the tile below or to the right shows. Each tile shows its first
/// `size - overlap` pixels, the last one all of them. `overlap` is below `size`.
fn span(i: u64, size: u32, overlap: u32, n: u64, end: u64) -> (i64, u32) {
    let adv = u64::from(size.saturating_sub(overlap));
    let Some(at) = i.checked_mul(adv) else {
        return (i64::MAX, 0);
    };
    let shown = if i.saturating_add(1) == n {
        u64::from(size)
    } else {
        adv
    };
    // a length of at most `size`, a u32; a start past `i64` shows nothing
    let len = u32::try_from(shown.min(end.saturating_sub(at))).unwrap_or(u32::MAX);
    match i64::try_from(at) {
        Ok(at) => (at, len),
        Err(_) => (i64::MAX, 0),
    }
}

/// The items of a level of `cols` x `rows` stored tiles of `tile` pixels overlapping by
/// `overlap`, `extent` (width, height) the level's size: each tile where it shows, its chunk
/// the tile's index in the TIFF grid. Tiles showing nothing are left out. The items do not
/// overlap, so their order is not a paint order.
pub(super) fn items(
    tile: Size,
    overlap: (u32, u32),
    cols: u64,
    rows: u64,
    extent: (u64, u64),
) -> Vec<Placed> {
    let mut out = Vec::new();
    for row in 0..rows {
        let (py, ph) = span(row, tile.h, overlap.1, rows, extent.1);
        for col in 0..cols {
            let (px, pw) = span(col, tile.w, overlap.0, cols, extent.0);
            if pw == 0 || ph == 0 {
                continue;
            }
            out.push(Placed {
                dst: Rect::new(px, py, pw, ph),
                src: Point::default(),
                chunk: row.saturating_mul(cols).saturating_add(col),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn spans_partition_the_level() {
        // 4 tiles of 10 with 3 overlapping: the level is 40 - 3 * 3 = 31 wide
        let (size, overlap, n, end) = (10, 3, 4, 31);
        let mut next = 0;
        for i in 0..n {
            let (at, len) = span(i, size, overlap, n, end);
            assert_eq!(at, next, "tile {i} starts where the previous one ends");
            assert_eq!(len, if i < 3 { 7 } else { 10 });
            next = at + i64::from(len);
        }
        assert_eq!(next, end as i64);
        // without overlap: a plain grid, the last tile cut at the level's end
        assert_eq!(span(2, 10, 0, 3, 25), (20, 5));
    }

    /// Where a tile shows: every tile its advance, the last one whole, cut at the level's end.
    #[rstest]
    #[case(0, 10, 3, 4, 31, (0, 7))]
    #[case(3, 10, 3, 4, 31, (21, 10))]
    #[case(3, 10, 3, 4, 25, (21, 4))]
    #[case(3, 10, 3, 4, 20, (21, 0))]
    #[case(0, 10, 3, 1, 8, (0, 8))]
    #[case(0, 10, 3, 1, 100, (0, 10))]
    #[case(1, u32::MAX, 0, 2, u64::MAX, (i64::from(u32::MAX), u32::MAX))]
    #[case(2, 10, 0, 3, 25, (20, 5))]
    // a start past i64 shows nothing
    #[case(u64::MAX / 2, 4, 0, u64::MAX, u64::MAX, (i64::MAX, 0))]
    #[case(u64::MAX, 4, 0, u64::MAX, u64::MAX, (i64::MAX, 0))]
    fn spans(
        #[case] i: u64,
        #[case] size: u32,
        #[case] overlap: u32,
        #[case] n: u64,
        #[case] end: u64,
        #[case] want: (i64, u32),
    ) {
        assert_eq!(span(i, size, overlap, n, end), want);
    }

    /// The items cover the level once, each pixel by the tile shown there: the
    /// tile at `v / advance`, the last one for the rest.
    #[test]
    fn items_cover_the_level_once() {
        let tile = Size { w: 10, h: 8 };
        let (cols, rows, extent) = (4, 3, (31, 8 * 3 - 2 * 2));
        let items = items(tile, (3, 2), cols, rows, extent);
        assert_eq!(items.len(), 12);
        let shows = |v: i64, adv: i64, n: u64| (v / adv).min(n as i64 - 1) as u64;
        for y in 0..extent.1 as i64 {
            for x in 0..extent.0 as i64 {
                let hits: Vec<u64> = items
                    .iter()
                    .filter(|it| it.dst.intersect(&Rect::new(x, y, 1, 1)).is_some())
                    .map(|it| it.chunk)
                    .collect();
                assert_eq!(
                    hits,
                    [shows(y, 6, rows) * cols + shows(x, 7, cols)],
                    "pixel {x},{y}"
                );
            }
        }
        assert!(items.iter().all(|it| it.src == Point::default()));
    }

    /// A level cut before its last tiles (an extent smaller than the tiles reach) leaves out the
    /// tiles that show nothing.
    #[test]
    fn tiles_past_the_level_are_left_out() {
        let items = items(Size { w: 10, h: 10 }, (3, 0), 4, 1, (20, 10));
        let chunks: Vec<u64> = items.iter().map(|i| i.chunk).collect();
        assert_eq!(chunks, [0, 1, 2]);
        assert_eq!(items[2].dst, Rect::new(14, 0, 6, 10));
    }
}
