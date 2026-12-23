//! Data regions from the tiles a level holds: one box around each group of tiles touching by an
//! edge (what the Philips SDK reports for iSyntax v1, applied to every tiled format).

use std::collections::{HashMap, VecDeque};

use crate::core::{
    cursor::{saturating_usize, wide},
    geom::{Grid, Region},
};

/// A box of grid cells: columns `c0..c1`, rows `r0..r1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CellBox {
    pub c0: u64,
    pub r0: u64,
    pub c1: u64,
    pub r1: u64,
}

/// Boxes around the groups of edge-connected cells set in `present` (row major, `cols` wide),
/// in the order of their first cell.
pub(crate) fn cell_groups(present: &[bool], cols: u64) -> Vec<CellBox> {
    let mut groups = Vec::new();
    if cols == 0 {
        return groups;
    }
    // cells are indices of `present`: a grid wider than usize has its cells in row 0, as one of
    // usize::MAX columns does
    let cols = saturating_usize(cols);
    let rows = present.len() / cols;
    let mut seen = vec![false; present.len()];
    let mut queue = VecDeque::new();
    for start in 0..present.len() {
        if !present[start] || seen[start] {
            continue;
        }
        let (mut c0, mut r0) = (start % cols, start / cols);
        let (mut c1, mut r1) = (c0, r0);
        seen[start] = true;
        queue.push_back(start);
        while let Some(i) = queue.pop_front() {
            let (c, r) = (i % cols, i / cols);
            (c0, c1, r0, r1) = (c0.min(c), c1.max(c), r0.min(r), r1.max(r));
            let next = [
                (c > 0).then(|| i - 1),
                (c + 1 < cols).then(|| i + 1),
                (r > 0).then(|| i - cols),
                (r + 1 < rows).then(|| i + cols),
            ];
            for n in next.into_iter().flatten() {
                if present[n] && !seen[n] {
                    seen[n] = true;
                    queue.push_back(n);
                }
            }
        }
        groups.push(CellBox {
            c0: c0 as u64,
            r0: r0 as u64,
            c1: c1 as u64 + 1,
            r1: r1 as u64 + 1,
        });
    }
    groups
}

/// [`cell_groups`] of a level's tile grid, in its pixels (clipped to the level).
pub(crate) fn grid_regions(present: &[bool], grid: &Grid) -> Vec<Region> {
    in_pixels(cell_groups(present, grid.cols()), grid)
}

/// The box around `a` and `b`.
pub(crate) fn union(a: Region, b: Region) -> Region {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    let right = |r: Region| r.x.saturating_add_unsigned(r.width);
    let bottom = |r: Region| r.y.saturating_add_unsigned(r.height);
    Region {
        x,
        y,
        width: right(a).max(right(b)).abs_diff(x),
        height: bottom(a).max(bottom(b)).abs_diff(y),
    }
}

/// [`sparse_cell_groups`] of a level's tile grid, in its pixels (clipped to the level); the whole
/// level when it holds every cell.
pub(crate) fn sparse_grid_regions(cells: &[u64], grid: &Grid) -> Vec<Region> {
    if grid.chunks() == Some(wide(cells.len())) {
        return vec![Region {
            x: 0,
            y: 0,
            width: grid.extent.w,
            height: grid.extent.h,
        }];
    }
    in_pixels(sparse_cell_groups(cells, grid.cols(), grid.rows()), grid)
}

/// Boxes of cells in the grid's pixels, clipped to the level.
fn in_pixels(groups: Vec<CellBox>, grid: &Grid) -> Vec<Region> {
    let (tw, th) = (u64::from(grid.tile.w), u64::from(grid.tile.h));
    groups
        .into_iter()
        .map(|CellBox { c0, r0, c1, r1 }| {
            let (x0, y0) = (c0 * tw, r0 * th);
            Region {
                x: x0 as i64,
                y: y0 as i64,
                width: (c1 * tw).min(grid.extent.w) - x0,
                height: (r1 * th).min(grid.extent.h) - y0,
            }
        })
        .collect()
}

/// [`cell_groups`] of the cells listed in `cells` (row-major indices, sorted, distinct, inside a
/// `cols` x `rows` grid): memory follows the cells held, not the grid, which a header declares
/// (a DICOM file of a few frames may claim a matrix of 2^62 one-pixel tiles).
pub(crate) fn sparse_cell_groups(cells: &[u64], cols: u64, rows: u64) -> Vec<CellBox> {
    let mut groups = Vec::new();
    let mut seen = vec![false; cells.len()];
    let mut queue = VecDeque::new();
    let at = |i: u64| cells.binary_search(&i).ok();
    for start in 0..cells.len() {
        if seen[start] {
            continue;
        }
        let first = cells[start];
        let (mut c0, mut r0) = (first % cols, first / cols);
        let (mut c1, mut r1) = (c0, r0);
        seen[start] = true;
        queue.push_back(first);
        while let Some(i) = queue.pop_front() {
            let (c, r) = (i % cols, i / cols);
            (c0, c1, r0, r1) = (c0.min(c), c1.max(c), r0.min(r), r1.max(r));
            let next = [
                (c > 0).then(|| i - 1),
                (c + 1 < cols).then(|| i + 1),
                (r > 0).then(|| i - cols),
                (r + 1 < rows).then(|| i + cols),
            ];
            for j in next.into_iter().flatten().filter_map(at) {
                if !seen[j] {
                    seen[j] = true;
                    queue.push_back(cells[j]);
                }
            }
        }
        groups.push(CellBox {
            c0,
            r0,
            c1: c1 + 1,
            r1: r1 + 1,
        });
    }
    groups
}

/// Boxes around the groups of edge-connected cells, each cell placed at its own rectangle (tiles
/// at measured positions): `cells` are (col, row, where the tile is).
pub(crate) fn placed_groups(cells: &[(i64, i64, Region)]) -> Vec<Region> {
    let at: HashMap<(i64, i64), usize> = cells
        .iter()
        .enumerate()
        .map(|(i, &(c, r, _))| ((c, r), i))
        .collect();
    let mut order: Vec<usize> = at.values().copied().collect();
    order.sort_unstable_by_key(|&i| (cells[i].1, cells[i].0));
    let mut seen = vec![false; cells.len()];
    let mut groups = Vec::new();
    let mut queue = VecDeque::new();
    for start in order {
        if seen[start] {
            continue;
        }
        seen[start] = true;
        queue.push_back(start);
        let (mut x0, mut y0, mut x1, mut y1) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
        while let Some(i) = queue.pop_front() {
            let (c, r, g) = cells[i];
            x0 = x0.min(g.x);
            y0 = y0.min(g.y);
            x1 = x1.max(g.x + g.width as i64);
            y1 = y1.max(g.y + g.height as i64);
            for n in [(c - 1, r), (c + 1, r), (c, r - 1), (c, r + 1)] {
                if let Some(&j) = at.get(&n)
                    && !seen[j]
                {
                    seen[j] = true;
                    queue.push_back(j);
                }
            }
        }
        groups.push(Region {
            x: x0,
            y: y0,
            width: (x1 - x0) as u64,
            height: (y1 - y0) as u64,
        });
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::geom::{Extent, Point, Size};
    use rstest::rstest;

    /// 3x2 tiles of 100 pixels over 250x150: the last column and row partial.
    fn grid_250x150() -> Grid {
        Grid {
            extent: Extent { w: 250, h: 150 },
            tile: Size { w: 100, h: 100 },
            origin: Point::default(),
            clipped_edge: false,
        }
    }

    /// Edge-connected groups, in the order of their first cell: corners do not join, nor do
    /// cells adjacent in memory across a row end.
    #[rustfmt::skip]
    #[rstest]
    // an L of three cells, and a cell touching it by a corner only
    #[case::l_and_corner(&[
        true,  false, false, false,
        true,  true,  false, false,
        false, false, true,  false,
    ], 4, &[(0, 0, 2, 2), (2, 2, 3, 3)])]
    #[case::none_held(&[false; 6], 3, &[])]
    #[case::no_cells(&[], 3, &[])]
    #[case::zero_columns(&[true, true], 0, &[])]
    #[case::one_cell(&[true], 1, &[(0, 0, 1, 1)])]
    #[case::all(&[true; 4], 2, &[(0, 0, 2, 2)])]
    // a U: the two arms join through the bottom row
    #[case::u_shape(&[
        true, false, true,
        true, false, true,
        true, true,  true,
    ], 3, &[(0, 0, 3, 3)])]
    // a ring around a hole
    #[case::ring(&[
        true, true,  true,
        true, false, true,
        true, true,  true,
    ], 3, &[(0, 0, 3, 3)])]
    #[case::two_columns(&[
        true, false, true,
        true, false, true,
    ], 3, &[(0, 0, 1, 2), (2, 0, 3, 2)])]
    // cells 1 and 2 follow each other in memory but sit on different rows and columns
    #[case::no_wrap_across_rows(&[false, true, true, false], 2, &[(1, 0, 2, 1), (0, 1, 1, 2)])]
    #[case::one_column(&[true, false, true, true], 1, &[(0, 0, 1, 1), (0, 2, 1, 4)])]
    // a later group whose box starts left of an earlier one
    #[case::first_cell_order(&[
        false, false, true,
        true,  false, true,
    ], 3, &[(2, 0, 3, 2), (0, 1, 1, 2)])]
    fn groups_join_by_edges_only(
        #[case] present: &[bool],
        #[case] cols: u64,
        #[case] want: &[(u64, u64, u64, u64)],
    ) {
        let want: Vec<CellBox> = want
            .iter()
            .map(|&(c0, r0, c1, r1)| CellBox { c0, r0, c1, r1 })
            .collect();
        assert_eq!(cell_groups(present, cols), want);
        if let Some(rows) = (present.len() as u64).checked_div(cols) {
            let cells: Vec<u64> = (0..present.len() as u64)
                .filter(|&i| present[i as usize])
                .collect();
            assert_eq!(sparse_cell_groups(&cells, cols, rows), want);
        }
    }

    #[test]
    fn sparse_groups_match_the_dense_ones() {
        // pseudo-random grids of every shape up to 9x9, a third of the cells held
        let mut x = 0x9e37_79b9_u32;
        for cols in 1..10u64 {
            for rows in 1..10u64 {
                let present: Vec<bool> = (0..cols * rows)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 17;
                        x ^= x << 5;
                        x.is_multiple_of(3)
                    })
                    .collect();
                let cells: Vec<u64> = (0..cols * rows).filter(|&i| present[i as usize]).collect();
                assert_eq!(
                    sparse_cell_groups(&cells, cols, rows),
                    cell_groups(&present, cols),
                    "{cols}x{rows}"
                );
            }
        }
    }

    #[test]
    fn sparse_groups_of_a_huge_grid_cost_its_cells() {
        // 2^31 x 2^31 cells declared, three held: two touching, one far away
        let n = 1u64 << 31;
        let cells = [5, 6, n * n - 1];
        assert_eq!(
            sparse_cell_groups(&cells, n, n),
            [
                CellBox {
                    c0: 5,
                    r0: 0,
                    c1: 7,
                    r1: 1
                },
                CellBox {
                    c0: n - 1,
                    r0: n - 1,
                    c1: n,
                    r1: n
                }
            ]
        );
    }

    #[test]
    fn grid_regions_clip_to_the_level() {
        let grid = grid_250x150();
        // 3x2 tiles, the last column and row partial; all present: the whole level
        let all = grid_regions(&[true; 6], &grid);
        assert_eq!(
            all,
            [Region {
                x: 0,
                y: 0,
                width: 250,
                height: 150
            }]
        );
    }

    #[test]
    fn placed_groups_use_tile_positions() {
        let r = |x, y| Region {
            x,
            y,
            width: 10,
            height: 10,
        };
        // (0,0) and (1,0) touch on the grid, overlap a little in pixels; (5,5) alone
        let cells = [(0, 0, r(-1, 2)), (1, 0, r(8, 3)), (5, 5, r(50, 50))];
        assert_eq!(
            placed_groups(&cells),
            [
                Region {
                    x: -1,
                    y: 2,
                    width: 19,
                    height: 11
                },
                r(50, 50)
            ]
        );
    }

    /// Boxes in pixels, the last column and row cut at the level's edges.
    #[test]
    fn regions_in_pixels_are_clipped() {
        let grid = grid_250x150();
        // tile 0 alone; tiles 2 and 5 (the cut column) together
        let present = [true, false, true, false, false, true];
        let want = [
            Region {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
            Region {
                x: 200,
                y: 0,
                width: 50,
                height: 150,
            },
        ];
        assert_eq!(grid_regions(&present, &grid), want);
        assert_eq!(sparse_grid_regions(&[0, 2, 5], &grid), want);
        assert!(sparse_grid_regions(&[], &grid).is_empty());
    }

    fn at(x: i64, y: i64) -> Region {
        Region {
            x,
            y,
            width: 10,
            height: 10,
        }
    }

    /// Groups in the order of their top-left grid cell (row, then column), whatever the order
    /// of the cells.
    #[test]
    fn placed_groups_in_grid_order() {
        let cells = [
            (5, 1, at(500, 100)),
            (0, 3, at(0, 300)),
            (2, 0, at(200, 0)),
            (2, 1, at(205, 95)),
        ];
        assert_eq!(
            placed_groups(&cells),
            [
                Region {
                    x: 200,
                    y: 0,
                    width: 15,
                    height: 105
                },
                at(500, 100),
                at(0, 300)
            ]
        );
        assert!(placed_groups(&[]).is_empty());
        // negative positions and a cell at i64::MIN's neighbourhood of the grid
        let far = [
            (i64::MIN + 1, 0, at(-50, -60)),
            (i64::MIN + 2, 0, at(-40, -60)),
        ];
        assert_eq!(
            placed_groups(&far),
            [Region {
                x: -50,
                y: -60,
                width: 20,
                height: 10
            }]
        );
    }

    #[rstest]
    #[case::apart((100, 0, 10, 10), (0, 50, 20, 5), (0, 0, 110, 55))]
    #[case::nested((0, 0, 100, 100), (10, 10, 5, 5), (0, 0, 100, 100))]
    #[case::negative((-10, -20, 5, 5), (0, 0, 1, 1), (-10, -20, 11, 21))]
    #[case::empty((7, 8, 0, 0), (7, 8, 0, 0), (7, 8, 0, 0))]
    fn the_box_around_two(
        #[case] a: (i64, i64, u64, u64),
        #[case] b: (i64, i64, u64, u64),
        #[case] want: (i64, i64, u64, u64),
    ) {
        let region = |(x, y, width, height)| Region {
            x,
            y,
            width,
            height,
        };
        assert_eq!(union(region(a), region(b)), region(want));
        assert_eq!(union(region(b), region(a)), region(want));
    }
}
