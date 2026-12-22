//! Valid data envelopes, as the Philips SDK reports them: orthogonal polygons at level 0 (the
//! header's, iSyntax v2; boxes around the groups of level-0 tiles present, v1), eroded at each
//! level like its valid range, then cut into vertical strips.

use std::collections::{BTreeMap, HashMap};

use crate::{
    core::geom::Region,
    formats::regions::{CellBox, cell_groups},
};

/// A polygon's vertices, in any order; pixels from its smallest x / y are in it, up to its largest
/// excluded. Level-0 API pixels.
pub(super) type Polygon = Vec<(i64, i64)>;

/// Most envelopes and vertices per envelope kept as a header gives them: strips cost vertices
/// cubed.
const MAX_ENVELOPES: usize = 1024;
const MAX_VERTICES: usize = 256;
/// Most vertices of all envelopes kept so: the strips of each level then take at most about a
/// billion edge tests (16 envelopes of 256 vertices), once per slide.
const MAX_TOTAL_VERTICES: usize = 4096;
/// Largest vertex coordinate kept: past any level.
const MAX_COORD: i64 = 1 << 40;

/// Header polygons (padded level-0 grid pixels) moved to API pixels; fewer than 4 vertices, or
/// any off the image by far, dropped. A polygon past [`MAX_VERTICES`], or one that would bring
/// those kept past [`MAX_TOTAL_VERTICES`], becomes the box around it, and the polygons past
/// [`MAX_ENVELOPES`] one box around them all: the area reported grows, none is reported empty.
pub(super) fn from_header(mut polygons: Vec<Polygon>, pad: i64) -> Vec<Polygon> {
    polygons.retain(|p| {
        p.len() >= 4
            && p.iter().all(|&(x, y)| {
                let r = -MAX_COORD..=MAX_COORD;
                r.contains(&x) && r.contains(&y)
            })
    });
    let past = polygons.split_off(polygons.len().min(MAX_ENVELOPES));
    let mut total = 0;
    for p in &mut polygons {
        if p.len() <= MAX_VERTICES && total + p.len() <= MAX_TOTAL_VERTICES {
            total += p.len();
        } else {
            *p = around(p);
        }
    }
    if !past.is_empty() {
        polygons.push(around(&past.concat()));
    }
    for (x, y) in polygons.iter_mut().flatten() {
        (*x, *y) = (*x - pad, *y - pad);
    }
    polygons
}

/// The box around `vertices` (one at least), as a polygon.
fn around(vertices: &[(i64, i64)]) -> Polygon {
    let (mut x0, mut y0, mut x1, mut y1) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
    for &(x, y) in vertices {
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
    }
    vec![(x0, y0), (x1, y0), (x0, y1), (x1, y1)]
}

/// The box around each group of edge-connected level-0 tiles present (`present` row major,
/// `cols` wide, `tile` pixels a side), in API pixels, clipped to the `w` x `h` image.
pub(super) fn from_tiles(
    present: &[bool],
    cols: u64,
    tile: i64,
    pad: i64,
    w: i64,
    h: i64,
) -> Vec<Polygon> {
    cell_groups(present, cols)
        .into_iter()
        .filter_map(|CellBox { c0, r0, c1, r1 }| {
            let x0 = (c0 as i64 * tile - pad).max(0);
            let y0 = (r0 as i64 * tile - pad).max(0);
            let x1 = (c1 as i64 * tile - pad).min(w);
            let y1 = (r1 as i64 * tile - pad).min(h);
            (x1 > x0 && y1 > y0).then(|| vec![(x0, y0), (x1, y0), (x0, y1), (x1, y1)])
        })
        .collect()
}

/// Box around every envelope at level 0, clipped to the `w` x `h` image; `None` without
/// envelopes or when it misses the image.
pub(super) fn bounds(polygons: &[Polygon], w: i64, h: i64) -> Option<Region> {
    let points = || polygons.iter().flatten();
    let x0 = points().map(|p| p.0).min()?.max(0);
    let y0 = points().map(|p| p.1).min()?.max(0);
    let x1 = points().map(|p| p.0).max()?.min(w);
    let y1 = points().map(|p| p.1).max()?.min(h);
    (x1 > x0 && y1 > y0).then(|| Region {
        x: x0,
        y: y0,
        width: (x1 - x0) as u64,
        height: (y1 - y0) as u64,
    })
}

/// The envelopes' rectangles at `level`, in SDK pixels of that level.
pub(super) fn regions(polygons: &[Polygon], level: u32) -> Vec<Region> {
    polygons
        .iter()
        .flat_map(|p| strips(&erode(p, level)))
        .filter(|r| r.width > 0 && r.height > 0)
        .collect()
}

/// An edge: `at` its x (vertical) or y (horizontal), spanning `from` to `to` on the other axis.
#[derive(Clone, Copy)]
struct Edge {
    at: i64,
    from: i64,
    to: i64,
}

/// First pixel of a range after `levels` wavelet levels: `ceil(v / 2) + 1` each.
fn erode_start(mut v: i64, levels: u32) -> i64 {
    for _ in 0..levels {
        v = -(-v).div_euclid(2) + 1;
    }
    v
}

/// Last pixel (included) of a range after `levels` wavelet levels: `floor(v / 2) - 1` each.
fn erode_end(mut v: i64, levels: u32) -> i64 {
    for _ in 0..levels {
        v = v.div_euclid(2) - 1;
    }
    v
}

/// The vertices of each column (vertical edges) or row (horizontal ones), sorted and paired: an
/// orthogonal polygon is its vertex set.
fn edges(polygon: &[(i64, i64)], vertical: bool) -> Vec<Edge> {
    let mut lines: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for &(x, y) in polygon {
        let (at, v) = if vertical { (x, y) } else { (y, x) };
        lines.entry(at).or_default().push(v);
    }
    let mut out = Vec::new();
    for (at, mut vs) in lines {
        vs.sort_unstable();
        for &[from, to] in vs.as_chunks::<2>().0 {
            out.push(Edge { at, from, to });
        }
    }
    out
}

/// Whether pixel (x, y) is in the polygon: an odd number of vertical edges on its left.
fn contains(vertical: &[Edge], x: i64, y: i64) -> bool {
    vertical
        .iter()
        .filter(|e| e.at <= x && e.from <= y && y < e.to)
        .count()
        % 2
        == 1
}

/// The polygon at `level`: each edge moved as the SDK erodes a range, by whether the polygon
/// starts or ends there.
fn erode(polygon: &[(i64, i64)], level: u32) -> Polygon {
    let vertical = edges(polygon, true);
    let horizontal = edges(polygon, false);
    let moved_edge = |starts: bool, at: i64| {
        if starts {
            erode_start(at, level)
        } else {
            erode_end(at - 1, level) + 1
        }
    };
    let mut moved: HashMap<(i64, i64), (i64, i64)> = HashMap::new();
    for e in &vertical {
        // the polygon starts at this edge when it holds the pixel on its right
        let x = moved_edge(contains(&vertical, e.at, e.from), e.at);
        moved.entry((e.at, e.from)).or_default().0 = x;
        moved.entry((e.at, e.to)).or_default().0 = x;
    }
    for e in &horizontal {
        // ... below it
        let y = moved_edge(contains(&vertical, e.from, e.at), e.at);
        moved.entry((e.from, e.at)).or_default().1 = y;
        moved.entry((e.to, e.at)).or_default().1 = y;
    }
    polygon
        .iter()
        .map(|p| moved.get(p).copied().unwrap_or_default())
        .collect()
}

/// Vertical strips of the polygon (between consecutive vertex x), the runs of rows inside it;
/// a strip extends the previous one when it spans the same rows right before.
fn strips(polygon: &[(i64, i64)]) -> Vec<Region> {
    let vertical = edges(polygon, true);
    let mut xs: Vec<i64> = vertical.iter().map(|e| e.at).collect();
    let mut ys: Vec<i64> = vertical.iter().flat_map(|e| [e.from, e.to]).collect();
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();
    let mut out: Vec<Region> = Vec::new();
    for xw in xs.windows(2) {
        let (x0, x1) = (xw[0], xw[1]);
        let mut run: Option<(i64, i64)> = None;
        let flush =
            |run: &mut Option<(i64, i64)>, out: &mut Vec<Region>| {
                let Some((y0, y1)) = run.take() else { return };
                let strip = Region {
                    x: x0,
                    y: y0,
                    width: (x1 - x0) as u64,
                    height: (y1 - y0) as u64,
                };
                match out.iter_mut().rev().find(|s| {
                    s.x + s.width as i64 == x0 && s.y == strip.y && s.height == strip.height
                }) {
                    Some(prev) => prev.width += strip.width,
                    None => out.push(strip),
                }
            };
        for yw in ys.windows(2) {
            if contains(&vertical, x0, yw[0]) {
                match run {
                    Some((_, end)) if end == yw[0] => run.as_mut().unwrap().1 = yw[1],
                    _ => {
                        flush(&mut run, &mut out);
                        run = Some((yw[0], yw[1]));
                    }
                }
            }
        }
        flush(&mut run, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i64, y: i64, width: u64, height: u64) -> Region {
        Region {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn erosion_follows_the_valid_range() {
        // level 0 range [0, 999]: level 1 starts at 1, ends at 498; level 2 at 2 and 248
        assert_eq!((erode_start(0, 1), erode_end(999, 1)), (1, 498));
        assert_eq!((erode_start(0, 2), erode_end(999, 2)), (2, 248));
        // negative values round as the SDK does (floor)
        assert_eq!((erode_start(-3, 1), erode_end(-3, 1)), (0, -3));
    }

    #[test]
    fn an_l_shape_cuts_into_strips() {
        // [0,10) x [0,20) and [10,30) x [10,20)
        let l = vec![(0, 0), (10, 0), (10, 10), (30, 10), (30, 20), (0, 20)];
        assert_eq!(strips(&l), [r(0, 0, 10, 20), r(10, 10, 20, 10)]);
        // a rectangle is one strip
        let rect = vec![(0, 0), (8, 0), (0, 4), (8, 4)];
        assert_eq!(strips(&rect), [r(0, 0, 8, 4)]);
    }

    #[test]
    fn rectangles_erode_per_edge() {
        let rect = vec![(0, 0), (100, 0), (0, 50), (100, 50)];
        // start 0 -> 1, end 99 -> 48 (+1 excluded): [1, 49) x [1, 24)
        assert_eq!(regions(&[rect], 1), [r(1, 1, 48, 23)]);
    }

    /// Header polygons: vertices far off any image dropped with their polygon; past
    /// [`MAX_TOTAL_VERTICES`] in all (strips cost vertices cubed), boxes.
    #[test]
    fn header_polygons_are_bounded() {
        let rect = |x: i64| vec![(x, 0), (x + 8, 0), (x, 4), (x + 8, 4)];
        let p = from_header(vec![rect(0), rect(i64::MIN), rect(1 << 41)], 2);
        assert_eq!(p, [vec![(-2, -2), (6, -2), (-2, 2), (6, 2)]]);
        let big: Polygon = (0..MAX_VERTICES as i64).map(|i| (i, i)).collect();
        let p = from_header(vec![big.clone(); MAX_ENVELOPES], 0);
        assert_eq!(p.len(), MAX_ENVELOPES);
        let kept = MAX_TOTAL_VERTICES / MAX_VERTICES;
        assert!(p[..kept].iter().all(|p| *p == big));
        let last = MAX_VERTICES as i64 - 1;
        let around = vec![(0, 0), (last, 0), (0, last), (last, last)];
        assert!(p[kept..].iter().all(|p| *p == around));
    }

    /// A staircase of more vertices than kept, and the envelopes past the number kept, are
    /// still reported: as the box around each, and around them all.
    #[test]
    fn polygons_past_the_limits_are_boxes() {
        let n = MAX_VERTICES as i64;
        let stairs: Polygon = [(0, 0), (0, n)]
            .into_iter()
            .chain((0..n).flat_map(|i| [(n - i, i), (n - i, i + 1)]))
            .collect();
        assert!(stairs.len() > MAX_VERTICES);
        let p = from_header(vec![stairs], 0);
        assert_eq!(regions(&p, 0), [r(0, 0, n as u64, n as u64)]);
        let rects = (0..MAX_ENVELOPES as i64 + 3)
            .map(|i| vec![(10 * i, 0), (10 * i + 8, 0), (10 * i, 4), (10 * i + 8, 4)])
            .collect();
        let p = from_header(rects, 0);
        assert_eq!(p.len(), MAX_ENVELOPES + 1);
        let got = regions(&p, 0);
        assert_eq!(got.last(), Some(&r(10 * MAX_ENVELOPES as i64, 0, 28, 4)));
    }

    #[test]
    fn v1_tile_groups_are_boxes() {
        // 2 groups on a 3x2 grid of 256 tiles, padding 45, image 600x400
        let present = [true, true, false, false, false, true];
        let p = from_tiles(&present, 3, 256, 45, 600, 400);
        assert_eq!(p.len(), 2);
        assert_eq!(bounds(&p[..1], 600, 400), Some(r(0, 0, 467, 211)));
        assert_eq!(bounds(&p[1..], 600, 400), Some(r(467, 211, 133, 189)));
    }
}
