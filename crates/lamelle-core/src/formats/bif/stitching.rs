//! The level-0 `<EncodeInfo>` XML of a BIF: where each scanned area sits, and where each of its
//! tiles goes, from the joints the scanner measured between neighbours.
//!
//! The stage moves on a grid: the joints between two columns give the same step on every row, and
//! those between two rows the same step on every column, within a pixel or so (standard deviation
//! 0.6 pixels on OS-2.bif), while one boundary differs from the next by tens of pixels. So each
//! boundary has one step, the median of its joints, and a tile sits at the sum of the steps
//! before it. A few missing or wrong joints among the others of a boundary change nothing, and
//! there is nothing to solve. Two cases are left: the only joint of a boundary is taken at its
//! word, and where the true steps vary along a boundary, tiles are off by that variation. `seams`
//! measures the result from the pixels.

use crate::{
    core::{
        error::{CorruptKind, Error, Feature, Result, corrupt, unsupported},
        geom::Region,
        source::Container,
    },
    formats::xml::parse_xml,
};

/// A damaged file.
fn damaged(detail: impl Into<String>) -> Error {
    corrupt(CorruptKind::Other, detail.into())
}

/// What no slide shows the geometry of: refused.
fn refused(detail: String) -> Error {
    unsupported(
        Container::Tiff,
        Feature::Layout(format!("BIF: {detail}").into()),
    )
}

/// A scanned area of the level-0 TIFF grid.
#[derive(Clone, Debug)]
pub(super) struct Area {
    pub(super) start_col: i64,
    pub(super) start_row: i64,
    pub(super) across: i64,
    pub(super) down: i64,
    /// The area's corner, left of and above every tile of it, level-0 pixels.
    pub(super) x: f64,
    pub(super) y: f64,
    /// Offsets of the columns and of the rows of tiles from the area's corner, level-0 pixels, one
    /// a column and one a row: a tile sits at the sum of the two. Rows are not level nor columns
    /// upright, so each offset has both coordinates.
    pub(super) columns: Vec<(f64, f64)>,
    pub(super) rows: Vec<(f64, f64)>,
}

impl Area {
    /// The tiles, row by row: column and row in the area, offset from its corner in level-0 pixels.
    pub(super) fn tiles(&self) -> impl Iterator<Item = (i64, i64, (f64, f64))> {
        (0..).zip(&self.rows).flat_map(move |(r, row)| {
            (0..)
                .zip(&self.columns)
                .map(move |(c, column)| (c, r, (column.0 + row.0, column.1 + row.1)))
        })
    }

    /// Right and bottom edge of the area from its corner, level-0 pixels.
    pub(super) fn extent(&self, tile: (u32, u32)) -> (f64, f64) {
        let last = |v: &[(f64, f64)]| {
            v.iter()
                .fold((f64::NEG_INFINITY, f64::NEG_INFINITY), |m, p| {
                    (m.0.max(p.0), m.1.max(p.1))
                })
        };
        let (column, row) = (last(&self.columns), last(&self.rows));
        (
            column.0 + row.0 + f64::from(tile.0),
            column.1 + row.1 + f64::from(tile.1),
        )
    }

    /// Where a level of downsample `ds` paints the area, of extent `(w, h)` ([`Area::extent`]):
    /// from its corner to its last tiles' far edges, rounded outward.
    pub(super) fn rect(&self, (w, h): (f64, f64), ds: f64) -> Region {
        let (x0, y0) = (self.x / ds, self.y / ds);
        let (x1, y1) = (x0 + w / ds, y0 + h / ds);
        let (x0, y0) = (x0.floor() as i64, y0.floor() as i64);
        Region {
            x: x0,
            y: y0,
            width: (x1.ceil() as i64 - x0) as u64,
            height: (y1.ceil() as i64 - y0) as u64,
        }
    }
}

/// A joint between two neighbouring tiles of an area, as the scanner measured it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Joint {
    /// `RIGHT` or `LEFT`: tile 2 right of tile 1; otherwise `UP`: tile 2 above tile 1.
    pub(super) horizontal: bool,
    pub(super) tile1: i64,
    pub(super) tile2: i64,
    /// Overlap along the joint's axis (`OverlapX` of a horizontal joint, `OverlapY` of a vertical
    /// one) and offset across it (the other value).
    pub(super) overlap: f64,
    pub(super) cross: f64,
    pub(super) confidence: f64,
}

fn attr_f(n: roxmltree::Node, a: &str) -> Result<f64> {
    n.attribute(a)
        .and_then(|v| v.trim().replace(',', ".").parse().ok())
        .ok_or_else(|| damaged(format!("BIF: attribute {a}")))
}

fn attr_i(n: roxmltree::Node, a: &str) -> Result<i64> {
    n.attribute(a)
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| damaged(format!("BIF: attribute {a}")))
}

pub(super) fn xml_text(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Most tiles in all areas of a slide: real ones hold up to about 6 000 (a 115 047 x 76 556
/// level 0 of 1024 x 1360 tiles).
const MAX_TILES: i64 = 1 << 22;

/// What the level-0 `<EncodeInfo>` says, no tile placed yet.
pub(super) struct Scan {
    /// The scanned areas at their stage positions, Y pointing up.
    pub(super) areas: Vec<Area>,
    /// The joints of each area.
    pub(super) joints: Vec<Vec<Joint>>,
    /// The mean step from a tile to the one on its right, and to the one below it, over the joints
    /// of every area; without any, the tile size.
    pub(super) right: (f64, f64),
    pub(super) below: (f64, f64),
    /// Whether a joint is `LEFT`, as DP 200 scanners write them.
    left: bool,
}

/// Reads and checks the level-0 `<EncodeInfo>`.
pub(super) fn scan(xml: &str, tw: u32, th: u32) -> Result<Scan> {
    let doc = parse_xml(xml, "BIF EncodeInfo")?;
    let root = doc.root_element();
    let infos: Vec<_> = root
        .children()
        .filter(|c| c.has_tag_name("SlideStitchInfo"))
        .flat_map(|s| s.children().filter(|c| c.has_tag_name("ImageInfo")))
        .collect();
    let origins: Vec<_> = root
        .children()
        .filter(|c| c.has_tag_name("AoiOrigin"))
        .flat_map(|o| o.children().filter(|c| c.is_element()))
        .collect();
    if infos.len() != origins.len() {
        return Err(damaged(format!(
            "BIF: {} areas, {} origins",
            infos.len(),
            origins.len()
        )));
    }
    // the joints' values times their confidence, and the confidences: horizontal, then vertical
    let mut sums = [(0f64, 0f64, 0f64); 2];
    let mut areas = Vec::new();
    let mut joints: Vec<Vec<Joint>> = Vec::new();
    let mut left = false;
    // tiles placed in all areas: each is a few entries of the placement tables
    let mut tiles = 0;
    for (info, origin) in infos.iter().zip(&origins) {
        if info
            .attribute("AOIScanned")
            .is_some_and(|v| v.trim() == "0")
        {
            continue;
        }
        let (ox, oy) = (attr_i(*origin, "OriginX")?, attr_i(*origin, "OriginY")?);
        if ox % i64::from(tw) != 0 || oy % i64::from(th) != 0 {
            return Err(damaged("BIF: area origin not on the tile grid"));
        }
        let (across, down) = (attr_i(*info, "NumCols")?, attr_i(*info, "NumRows")?);
        if across < 1 || down < 1 || across > 1 << 20 || down > 1 << 20 {
            return Err(damaged(format!("BIF: area of {across}x{down} tiles")));
        }
        tiles += across * down;
        if tiles > MAX_TILES {
            return Err(damaged(format!(
                "BIF: areas of more than {MAX_TILES} tiles"
            )));
        }
        let mut area_joints = Vec::new();
        for j in info.children().filter(|c| c.has_tag_name("TileJointInfo")) {
            let conf = attr_f(j, "Confidence")? as i64 as f64;
            let horizontal = match j.attribute("Direction").map(str::trim) {
                Some(d @ ("RIGHT" | "LEFT")) => {
                    left |= d == "LEFT";
                    true
                }
                Some("UP") => false,
                // no slide shows where DOWN joints put their tiles
                d => return Err(refused(format!("joint direction {d:?}"))),
            };
            let (ox, oy) = (attr_f(j, "OverlapX")?, attr_f(j, "OverlapY")?);
            let (overlap, cross) = if horizontal { (ox, oy) } else { (oy, ox) };
            // as `place`: a joint of no or negative confidence is no measure
            if conf > 0.0 {
                if !(overlap.is_finite() && cross.is_finite()) {
                    return Err(damaged(format!("BIF: joint overlaps {ox} and {oy}")));
                }
                let sum = &mut sums[usize::from(!horizontal)];
                sum.0 += conf * overlap;
                sum.1 += conf * cross;
                sum.2 += conf;
            }
            area_joints.push(Joint {
                horizontal,
                tile1: attr_i(j, "Tile1")?,
                tile2: attr_i(j, "Tile2")?,
                overlap,
                cross,
                confidence: conf,
            });
        }
        joints.push(area_joints);
        areas.push(Area {
            start_col: ox / i64::from(tw),
            start_row: oy / i64::from(th),
            across,
            down,
            x: attr_f(*info, "Pos-X")? as i64 as f64,
            y: attr_f(*info, "Pos-Y")? as i64 as f64,
            columns: Vec::new(),
            rows: Vec::new(),
        });
    }
    let (tw_f, th_f) = (f64::from(tw), f64::from(th));
    let [(overlap_x, up), (overlap_y, left_by)] = sums.map(|(overlap, cross, weight)| {
        if weight > 0.0 {
            (overlap / weight, cross / weight)
        } else {
            (0.0, 0.0)
        }
    });
    // as the joints of a boundary (`place`)
    let (adv_x, adv_y) = (tw_f - overlap_x, th_f - overlap_y);
    // overlaps are a few pixels: reads plan one tile per advance, so a tiny (or NaN) one would
    // plan millions
    if !((tw_f / 2.0..=tw_f * 2.0).contains(&adv_x) && (th_f / 2.0..=th_f * 2.0).contains(&adv_y)) {
        return Err(damaged(format!(
            "BIF: tile advance {adv_x}x{adv_y} for {tw}x{th} tiles"
        )));
    }
    Ok(Scan {
        areas,
        joints,
        right: (adv_x, -up),
        below: (-left_by, adv_y),
        left,
    })
}

/// The scanned areas of the level-0 `<EncodeInfo>`, where the slide shows them.
pub(super) fn stitching(xml: &str, tw: u32, th: u32) -> Result<Vec<Area>> {
    let Scan {
        mut areas,
        joints,
        right,
        below,
        left,
    } = scan(xml, tw, th)?;
    // the Pos-X of LEFT slides (DP 200) counts from the glass's edge, not the scan's: the
    // leftmost area starts at 0 and the others keep their distance to it
    if left {
        let leftmost = areas.iter().map(|a| a.x).fold(f64::INFINITY, f64::min);
        for a in &mut areas {
            a.x -= leftmost;
        }
    }
    for (a, j) in areas.iter_mut().zip(&joints) {
        place(a, j, right, below, (tw, th))?;
    }
    // tiles placed left of their area's stage position: move every area right
    let min_x = areas.iter().map(|a| a.x).fold(0f64, f64::min);
    for a in &mut areas {
        a.x -= min_x;
    }
    // stage Y points up: flip so the topmost area starts at 0
    let heights: Vec<f64> = areas
        .iter()
        .map(|a| a.extent((tw, th)).1 as i64 as f64)
        .collect();
    let top = areas
        .iter()
        .zip(&heights)
        .map(|(a, h)| a.y + h)
        .fold(0f64, f64::max);
    for (a, h) in areas.iter_mut().zip(&heights) {
        a.y = top - a.y - h;
    }
    Ok(areas)
}

/// Column and row (from the top) of tile `n` of an area, as OpenSlide numbers them: from 1, rows
/// from the bottom, every other row right to left.
pub(super) fn tile_at(n: i64, across: i64, down: i64) -> Result<(i64, i64)> {
    if !(1..=across * down).contains(&n) {
        return Err(damaged(format!("BIF: tile {n} of {across}x{down}")));
    }
    let (t, mut col) = (n - 1, (n - 1) % across);
    let row = t / across;
    if row % 2 == 1 {
        col = across - col - 1;
    }
    Ok((col, down - row - 1))
}

/// Places the columns and the rows of the area, each a step after the one before: the median of
/// the joints between the two (`step`), or where no joint has a confidence the slide's mean
/// step, `right` or `below`.
fn place(
    a: &mut Area,
    joints: &[Joint],
    right: (f64, f64),
    below: (f64, f64),
    tile: (u32, u32),
) -> Result<()> {
    // the joints with a confidence: the column (row) after the boundary, the step across it
    let (mut to_column, mut to_row) = (Vec::new(), Vec::new());
    for j in joints {
        let ((c1, r1), (c2, r2)) = (
            tile_at(j.tile1, a.across, a.down)?,
            tile_at(j.tile2, a.across, a.down)?,
        );
        let ok = if j.horizontal {
            c2 == c1 + 1 && r2 == r1
        } else {
            c2 == c1 && r2 == r1 - 1
        };
        if !ok {
            return Err(damaged(format!(
                "BIF: joint of tiles {} and {} not between neighbours",
                j.tile1, j.tile2
            )));
        }
        if j.confidence <= 0.0 {
            continue;
        }
        if j.horizontal {
            // tile 2 sits `cross` pixels higher than tile 1
            to_column.push(Step {
                to: c2,
                x: f64::from(tile.0) - j.overlap,
                y: -j.cross,
                weight: j.confidence,
            });
        } else {
            // the tile above (2) sits `cross` pixels right of the one below (1)
            to_row.push(Step {
                to: r1,
                x: -j.cross,
                y: f64::from(tile.1) - j.overlap,
                weight: j.confidence,
            });
        }
    }
    a.columns = offsets(a.across, to_column, right);
    a.rows = offsets(a.down, to_row, below);
    // no tile left of or above the area's corner; the first tile keeps its stage position
    for line in [&mut a.columns, &mut a.rows] {
        let (x, y) = line
            .iter()
            .fold((0f64, 0f64), |m, p| (m.0.min(p.0), m.1.min(p.1)));
        for p in line {
            *p = (p.0 - x, p.1 - y);
        }
        a.x += x;
    }
    // steps past `f64` in all are refused
    let (w, h) = a.extent(tile);
    let finite = |p: &(f64, f64)| p.0.is_finite() && p.1.is_finite();
    if !(a.columns.iter().chain(&a.rows).all(finite) && finite(&(w, h)) && a.x.is_finite()) {
        return Err(damaged("BIF: tile placement out of range"));
    }
    Ok(())
}

/// What one joint says of the step to column (row) `to` from the one before.
struct Step {
    to: i64,
    x: f64,
    y: f64,
    weight: f64,
}

/// Offsets of `count` columns (rows) from the first: each the median step of its joints after the
/// one before, or `mean` without joints.
fn offsets(count: i64, mut steps: Vec<Step>, mean: (f64, f64)) -> Vec<(f64, f64)> {
    steps.sort_by_key(|s| s.to);
    let mut rest = &mut steps[..];
    let mut at = (0f64, 0f64);
    let mut out = vec![at];
    for to in 1..count {
        let (joints, after) = rest.split_at_mut(rest.partition_point(|s| s.to == to));
        rest = after;
        let step = if joints.is_empty() {
            mean
        } else {
            (median(joints, |s| s.x), median(joints, |s| s.y))
        };
        at = (at.0 + step.0, at.1 + step.1);
        out.push(at);
    }
    out
}

/// The least of the joints' values that at least half of their confidence does not exceed: a
/// value one of them has, never one between two. Whole pixels stay whole.
fn median(joints: &mut [Step], value: impl Fn(&Step) -> f64) -> f64 {
    joints.sort_by(|a, b| value(a).total_cmp(&value(b)));
    let half = joints.iter().map(|s| s.weight).sum::<f64>() / 2.0;
    let mut weight = 0.0;
    joints
        .iter()
        .find(|s| {
            weight += s.weight;
            weight >= half
        })
        .map_or(0.0, value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// Areas within the per-side limit but of a trillion tiles in all are refused before their
    /// placement tables are made.
    #[test]
    fn area_tile_counts_are_bounded() {
        let doc = |areas: &[(u32, u32)]| {
            let infos: String = areas
                .iter()
                .map(|(c, r)| {
                    format!("<ImageInfo NumCols=\"{c}\" NumRows=\"{r}\" Pos-X=\"0\" Pos-Y=\"0\"/>")
                })
                .collect();
            let origins: String = (0..areas.len())
                .map(|i| format!("<AOI{i} OriginX=\"0\" OriginY=\"0\"/>"))
                .collect();
            format!(
                "<EncodeInfo><SlideStitchInfo>{infos}</SlideStitchInfo>\
                 <AoiOrigin>{origins}</AoiOrigin></EncodeInfo>"
            )
        };
        for areas in [&[(1 << 20, 1 << 20)][..], &[(2048, 2048), (2048, 2048)]] {
            let e = stitching(&doc(areas), 256, 256).err().unwrap().to_string();
            assert!(e.contains("more than"), "{e}");
        }
    }

    /// 3 x 2: bottom row 1 2 3 left to right, top row 4 5 6 right to left; 1 x 3: one column.
    #[rstest]
    #[case(1, 3, 2, Ok((0, 1)))]
    #[case(3, 3, 2, Ok((2, 1)))]
    #[case(4, 3, 2, Ok((2, 0)))]
    #[case(6, 3, 2, Ok((0, 0)))]
    #[case(7, 3, 2, Err("BIF: tile 7 of 3x2"))]
    #[case(0, 3, 2, Err("BIF: tile 0 of 3x2"))]
    #[case(-1, 3, 2, Err("BIF: tile -1 of 3x2"))]
    #[case(i64::MAX, 3, 2, Err("BIF: tile 9223372036854775807 of 3x2"))]
    #[case(1, 1, 3, Ok((0, 2)))]
    #[case(2, 1, 3, Ok((0, 1)))]
    #[case(3, 1, 3, Ok((0, 0)))]
    #[case(1, 1, 1, Ok((0, 0)))]
    #[case(1 << 40, 1 << 20, 1 << 20, Ok((0, 0)))]
    fn tiles_are_numbered_from_the_bottom_back_and_forth(
        #[case] n: i64,
        #[case] across: i64,
        #[case] down: i64,
        #[case] want: std::result::Result<(i64, i64), &str>,
    ) {
        assert_eq!(
            tile_at(n, across, down).map_err(|e| e.to_string()),
            want.map_err(|m| damaged(m).to_string())
        );
    }

    fn joint(horizontal: bool, tile1: i64, tile2: i64, overlap: f64, cross: f64) -> Joint {
        Joint {
            horizontal,
            tile1,
            tile2,
            overlap,
            cross,
            confidence: 100.0,
        }
    }

    /// `place` on an area of `across` x `down` tiles of 1000 x 1000 pixels, its corner at
    /// (10.5, -3.2) and the mean steps (990, -1) and (2, 980).
    fn placed(across: i64, down: i64, joints: &[Joint]) -> Result<Area> {
        let mut a = Area {
            start_col: 0,
            start_row: 0,
            across,
            down,
            x: 10.5,
            y: -3.2,
            columns: Vec::new(),
            rows: Vec::new(),
        };
        place(&mut a, joints, (990.0, -1.0), (2.0, 980.0), (1000, 1000))?;
        Ok(a)
    }

    fn offsets_of(a: &Area) -> Vec<(f64, f64)> {
        a.tiles().map(|(_, _, at)| at).collect()
    }

    /// Bottom row: tiles 1 2 3; top row: tiles 6 5 4.
    #[test]
    fn a_boundary_has_one_step() {
        let joints = [
            // 24 px between columns 0 and 1, the right one 2 px higher, seen on one row
            joint(true, 1, 2, 24.0, 2.0),
            // columns 1 and 2: 4 px, and 0 with less confidence
            joint(true, 5, 4, 4.0, 0.0),
            Joint {
                confidence: 99.0,
                ..joint(true, 2, 3, 0.0, 0.0)
            },
            // the upper row 990 px above, 3 px to the right
            joint(false, 1, 6, 10.0, 3.0),
        ];
        let a = placed(3, 2, &joints).unwrap();
        // the columns at 0, 976 and 1972, the second 2 px higher; the lower row 3 px left
        assert_eq!(
            offsets_of(&a),
            [
                (3.0, 2.0),
                (979.0, 0.0),
                (1975.0, 0.0),
                (0.0, 992.0),
                (976.0, 990.0),
                (1972.0, 990.0)
            ]
        );
        // the corner moves 3 px left, so that the first tile keeps its stage position
        assert_eq!(a.x, 7.5);
        assert_eq!(a.extent((1000, 1000)), (2975.0, 1992.0));
        // joints between tiles that do not touch, or not one above the other
        for (j, tiles) in [
            (joint(true, 1, 3, 0.0, 0.0), "1 and 3"),
            (joint(false, 1, 5, 0.0, 0.0), "1 and 5"),
        ] {
            let e = placed(3, 2, &[j]).unwrap_err().to_string();
            let want = format!("BIF: joint of tiles {tiles} not between neighbours");
            assert_eq!(e, damaged(want).to_string());
        }
    }

    /// The median weighs each joint by its confidence, and is the value of one of them.
    #[rstest]
    #[case::one(&[(5.0, 1.0)], 5.0)]
    #[case::odd(&[(9.0, 1.0), (1.0, 1.0), (2.0, 1.0)], 2.0)]
    #[case::even(&[(24.0, 1.0), (0.0, 1.0)], 0.0)]
    #[case::weighted(&[(24.0, 100.0), (0.0, 99.0)], 24.0)]
    #[case::far(&[(1e300, 90.0), (3.0, 90.0), (-1e300, 90.0), (4.0, 90.0)], 3.0)]
    #[case::huge_weights(&[(1.0, 9e18), (2.0, 9e18), (3.0, 9e18)], 2.0)]
    fn medians(#[case] joints: &[(f64, f64)], #[case] want: f64) {
        let mut steps: Vec<Step> = joints
            .iter()
            .map(|&(x, weight)| Step {
                to: 1,
                x,
                y: 0.0,
                weight,
            })
            .collect();
        assert_eq!(median(&mut steps, |s| s.x), want);
        steps.reverse();
        assert_eq!(median(&mut steps, |s| s.x), want);
    }

    #[rstest]
    #[case::nul_ends(b"<a/>\0junk".to_vec(), "<a/>")]
    #[case::no_nul(b"<a/>".to_vec(), "<a/>")]
    #[case::nul_first(b"\0<a/>".to_vec(), "")]
    #[case::empty(Vec::new(), "")]
    #[case::invalid_utf8(vec![b'<', 0xff, b'>', 0, 0xfe], "<\u{fffd}>")]
    fn xmp_text(#[case] b: Vec<u8>, #[case] want: &str) {
        assert_eq!(xml_text(&b), want);
    }

    #[test]
    fn number_attributes() {
        let doc =
            roxmltree::Document::parse("<a f=\" 1,5 \" g=\"x\" i=\" -7 \" j=\"1.5\" k=\"1e3\"/>")
                .unwrap();
        let a = doc.root_element();
        assert_eq!(attr_f(a, "f").unwrap(), 1.5);
        assert_eq!(attr_f(a, "k").unwrap(), 1000.0);
        assert_eq!(attr_i(a, "i").unwrap(), -7);
        for (f, name) in [
            (attr_f(a, "g"), "g"),
            (attr_f(a, "none"), "none"),
            (attr_i(a, "j").map(|v| v as f64), "j"),
            (attr_i(a, "f").map(|v| v as f64), "f"),
        ] {
            assert_eq!(
                f.unwrap_err().to_string(),
                damaged(format!("BIF: attribute {name}")).to_string()
            );
        }
    }

    /// An `<EncodeInfo>` of `areas` (attributes of `ImageInfo`, its joints) and their origins.
    fn encode_info(areas: &[(&str, &str)], origins: &[&str]) -> String {
        let infos: String = areas
            .iter()
            .map(|(a, joints)| format!("<ImageInfo {a}>{joints}</ImageInfo>"))
            .collect();
        let origins: String = origins
            .iter()
            .enumerate()
            .map(|(i, o)| format!("<AOI{i} {o}/>"))
            .collect();
        format!(
            "<EncodeInfo><SlideStitchInfo>{infos}</SlideStitchInfo>\
             <AoiOrigin>{origins}</AoiOrigin></EncodeInfo>"
        )
    }

    const ONE: &str = "NumCols=\"1\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"";
    const ORIGIN: &str = "OriginX=\"0\" OriginY=\"0\"";

    fn right(t1: i64, t2: i64, overlap: f64, confidence: f64) -> String {
        format!(
            "<TileJointInfo Tile1=\"{t1}\" Tile2=\"{t2}\" Direction=\"RIGHT\" \
             OverlapX=\"{overlap}\" OverlapY=\"0\" Confidence=\"{confidence}\"/>"
        )
    }

    /// Stitching data refused, with the reason.
    #[rstest]
    #[case::origins_missing(encode_info(&[(ONE, "")], &[]), "BIF: 1 areas, 0 origins")]
    #[case::origin_off_grid(encode_info(&[(ONE, "")], &["OriginX=\"10\" OriginY=\"0\""]), "BIF: area origin not on the tile grid")]
    #[case::no_columns(encode_info(&[("NumCols=\"0\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"", "")], &[ORIGIN]), "BIF: area of 0x1 tiles")]
    #[case::too_many_rows(encode_info(&[("NumCols=\"1\" NumRows=\"1048577\" Pos-X=\"0\" Pos-Y=\"0\"", "")], &[ORIGIN]), "BIF: area of 1x1048577 tiles")]
    #[case::no_origin_x(encode_info(&[(ONE, "")], &["OriginY=\"0\""]), "BIF: attribute OriginX")]
    #[case::no_position(encode_info(&[("NumCols=\"1\" NumRows=\"1\" Pos-X=\"0\"", "")], &[ORIGIN]), "BIF: attribute Pos-Y")]
    #[case::down_joint(encode_info(&[("NumCols=\"1\" NumRows=\"2\" Pos-X=\"0\" Pos-Y=\"0\"", "<TileJointInfo Tile1=\"1\" Tile2=\"2\" Direction=\"DOWN\" OverlapX=\"0\" OverlapY=\"10\" Confidence=\"1\"/>")], &[ORIGIN]), "joint direction Some(\"DOWN\")")]
    #[case::joint_without_direction(encode_info(&[(ONE, "<TileJointInfo Tile1=\"1\" Tile2=\"2\" OverlapX=\"0\" OverlapY=\"0\" Confidence=\"1\"/>")], &[ORIGIN]), "joint direction None")]
    #[case::advance_too_small(encode_info(&[("NumCols=\"2\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"", &right(1, 2, 900.0, 100.0))], &[ORIGIN]), "BIF: tile advance 100x1000 for 1000x1000 tiles")]
    #[case::advance_too_large(encode_info(&[("NumCols=\"2\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"", &right(1, 2, -1001.0, 100.0))], &[ORIGIN]), "BIF: tile advance 2001x1000 for 1000x1000 tiles")]
    #[case::advance_nan(encode_info(&[("NumCols=\"2\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"", &right(1, 2, f64::NAN, 100.0))], &[ORIGIN]), "BIF: joint overlaps NaN and 0")]
    #[case::cross_nan(encode_info(&[("NumCols=\"2\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"", &right(1, 2, 10.0, 100.0).replace("OverlapY=\"0\"", "OverlapY=\"NaN\""))], &[ORIGIN]), "BIF: joint overlaps 10 and NaN")]
    #[case::cross_infinite(encode_info(&[("NumCols=\"2\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"", &right(1, 2, 10.0, 100.0).replace("OverlapY=\"0\"", "OverlapY=\"-inf\""))], &[ORIGIN]), "BIF: joint overlaps 10 and -inf")]
    #[case::joint_of_a_tile_outside(encode_info(&[("NumCols=\"2\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"", &right(1, 3, 10.0, 100.0))], &[ORIGIN]), "BIF: tile 3 of 2x1")]
    #[case::not_xml("<EncodeInfo>".to_string(), "BIF EncodeInfo: ")]
    fn stitching_refused(#[case] xml: String, #[case] msg: &str) {
        let e = stitching(&xml, 1000, 1000).expect_err("refused");
        assert!(e.to_string().contains(msg), "{e}");
    }

    /// A joint of no confidence is not used, whatever its overlaps.
    #[test]
    fn overlaps_of_a_joint_without_confidence_are_ignored() {
        let xml = encode_info(
            &[(
                "NumCols=\"2\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"",
                &right(1, 2, f64::NAN, 0.0),
            )],
            &[ORIGIN],
        );
        let areas = stitching(&xml, 1000, 1000).unwrap();
        assert_eq!(offsets_of(&areas[0]), [(0.0, 0.0), (1000.0, 0.0)]);
    }

    /// Areas not scanned are left out.
    #[test]
    fn stitching_without_areas() {
        assert!(stitching("<EncodeInfo/>", 1024, 1360).unwrap().is_empty());
        let xml = encode_info(
            &[("AOIScanned=\" 0 \" NumCols=\"0\" NumRows=\"0\"", "")],
            &["OriginX=\"1\""],
        );
        assert!(stitching(&xml, 1024, 1360).unwrap().is_empty());
    }

    /// Two areas of one tile: stage Y points up, so the higher Pos-Y is the top one; positions
    /// truncated to whole pixels.
    #[test]
    fn stitching_flips_areas() {
        let xml = encode_info(
            &[
                ("NumCols=\"1\" NumRows=\"1\" Pos-X=\"0.9\" Pos-Y=\"0\"", ""),
                (
                    "NumCols=\"1\" NumRows=\"1\" Pos-X=\"3000\" Pos-Y=\"5000,7\"",
                    "",
                ),
            ],
            &[
                "OriginX=\"0\" OriginY=\"0\"",
                "OriginX=\"2000\" OriginY=\"3000\"",
            ],
        );
        let areas = stitching(&xml, 1000, 1000).unwrap();
        let got: Vec<_> = areas
            .iter()
            .map(|a| (a.start_col, a.start_row, a.x, a.y))
            .collect();
        assert_eq!(got, [(0, 0, 0.0, 5000.0), (2, 3, 3000.0, 0.0)]);
    }

    /// Two areas of a DP 200 slide (`LEFT` joints): their Pos-X counts from the glass's edge, so
    /// the leftmost area starts at 0 and the other one keeps its distance to it. On such a slide
    /// the positions then differ as the areas' tiles do in the TIFF.
    #[test]
    fn areas_with_left_joints_keep_their_distance() {
        let joint = |overlap: u32| {
            format!(
                "<TileJointInfo Tile1=\"1\" Tile2=\"2\" Direction=\"LEFT\" \
                 OverlapX=\"{overlap}\" OverlapY=\"0\" Confidence=\"100\"/>"
            )
        };
        let (right_area, left_area) = (joint(24), joint(0));
        let xml = encode_info(
            &[
                (
                    "NumCols=\"2\" NumRows=\"1\" Pos-X=\"7000\" Pos-Y=\"4000\"",
                    right_area.as_str(),
                ),
                (
                    "NumCols=\"2\" NumRows=\"1\" Pos-X=\"4000\" Pos-Y=\"9000\"",
                    left_area.as_str(),
                ),
            ],
            &[
                "OriginX=\"3000\" OriginY=\"5000\"",
                "OriginX=\"0\" OriginY=\"0\"",
            ],
        );
        let areas = stitching(&xml, 1000, 1000).unwrap();
        let got: Vec<_> = areas.iter().map(|a| (a.x, a.y)).collect();
        assert_eq!(got, [(3000.0, 5000.0), (0.0, 0.0)]);
        assert_eq!(offsets_of(&areas[0]), [(0.0, 0.0), (976.0, 0.0)]);
    }

    /// A boundary without joints takes the mean step of the slide, offset across included, each
    /// joint weighed by its confidence; an area without joints is a regular grid of those steps.
    /// Joints of no or negative confidence count for neither.
    #[test]
    fn boundaries_without_joints_take_the_mean_step() {
        let joints = [
            right(1, 2, 10.0, 100.0).replace("OverlapY=\"0\"", "OverlapY=\"4\""),
            right(2, 3, 30.0, 300.0),
            right(3, 4, 900.0, -50.0),
        ]
        .concat();
        let xml = encode_info(
            &[
                (
                    "NumCols=\"4\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"5000\"",
                    &joints,
                ),
                ("NumCols=\"2\" NumRows=\"2\" Pos-X=\"0\" Pos-Y=\"0\"", ""),
            ],
            &[ORIGIN, ORIGIN],
        );
        let areas = stitching(&xml, 1000, 1000).unwrap();
        // 990 and 970 px by the joints, then their mean: 975 px right and 1 px up
        assert_eq!(
            offsets_of(&areas[0]),
            [(0.0, 5.0), (990.0, 1.0), (1960.0, 1.0), (2935.0, 0.0)]
        );
        assert_eq!(
            offsets_of(&areas[1]),
            [(0.0, 1.0), (975.0, 0.0), (0.0, 1001.0), (975.0, 1000.0)]
        );
    }

    /// A slide as an iScan writes it: 40 x 30 tiles; each column and each row boundary has a step of
    /// its own, rows drift up by 2 pixels a tile and columns left by 1 a tile, and each joint
    /// is off by up to a pixel. A third of the joints are missing, one in ten rows has none left of
    /// its last column, and one joint is wrong by tens of pixels with the confidence of the others.
    /// Every tile meets its neighbours where the scanner put them, joint or not.
    #[test]
    fn drifting_rows_with_missing_and_wrong_joints() {
        let (across, down) = (40i64, 30i64);
        let column = |c: i64| (900 + c * 7 % 25, -2);
        let row = |r: i64| (-1, 1230 + r * 11 % 40);
        let number = |c: i64, r: i64| {
            let up = down - 1 - r;
            up * across + if up % 2 == 0 { c } else { across - 1 - c } + 1
        };
        let mut joints = String::new();
        let mut add = |n: i64, dir: &str, tiles: (i64, i64), overlap: (i64, i64)| {
            joints += &format!(
                "<TileJointInfo Tile1=\"{}\" Tile2=\"{}\" Direction=\"{dir}\" OverlapX=\"{}\" \
                 OverlapY=\"{}\" Confidence=\"{}\"/>",
                tiles.0,
                tiles.1,
                overlap.0,
                overlap.1,
                90 + n % 10
            );
        };
        for r in 0..down {
            for c in 0..across {
                let n = r * across + c;
                let off = |k: i64| (n * k + r) % 3 - 1;
                let bare = r % 10 == 5 && c < across - 1;
                if c > 0 && n % 3 != 0 && !bare {
                    let (dx, dy) = column(c);
                    let overlap = (1000 - dx + off(5), -dy + off(7));
                    add(n, "RIGHT", (number(c - 1, r), number(c, r)), overlap);
                }
                if r > 0 && !bare && (n % 3 != 1 || c == across - 1) {
                    let (dx, dy) = row(r);
                    let wrong = if (c, r) == (20, 16) {
                        (-57, -69)
                    } else {
                        (0, 0)
                    };
                    let overlap = (-dx + off(11) + wrong.0, 1360 - dy + off(13) + wrong.1);
                    add(n, "UP", (number(c, r), number(c, r - 1)), overlap);
                }
            }
        }
        let xml = encode_info(
            &[(
                "NumCols=\"40\" NumRows=\"30\" Pos-X=\"0\" Pos-Y=\"0\"",
                &joints,
            )],
            &[ORIGIN],
        );
        let areas = stitching(&xml, 1000, 1360).unwrap();
        let at: Vec<(f64, f64)> = offsets_of(&areas[0]);
        let place = |c: i64, r: i64| at[(r * across + c) as usize];
        for r in 0..down {
            for c in 0..across {
                let (x, y) = place(c, r);
                for (known, before, step) in
                    [(c > 0, (c - 1, r), column(c)), (r > 0, (c, r - 1), row(r))]
                {
                    if known {
                        let (px, py) = place(before.0, before.1);
                        let (dx, dy) = (x - px - step.0 as f64, y - py - step.1 as f64);
                        assert!(
                            dx.abs() <= 1.0 && dy.abs() <= 1.0,
                            "({c}, {r}) after {before:?}: {dx}, {dy} off"
                        );
                    }
                }
            }
        }
    }

    /// Extent and painted rectangles of an area.
    #[test]
    fn area_geometry() {
        let a = placed(2, 1, &[joint(true, 1, 2, 50.0, -3.0)]).unwrap();
        assert_eq!(offsets_of(&a), [(0.0, 0.0), (950.0, 3.0)]);
        let extent = a.extent((1000, 1000));
        assert_eq!(extent, (1950.0, 1003.0));
        let rect = |x, y, width, height| Region {
            x,
            y,
            width,
            height,
        };
        assert_eq!(a.rect(extent, 1.0), rect(10, -4, 1951, 1004));
        assert_eq!(a.rect(extent, 2.0), rect(5, -2, 976, 502));
    }

    /// A joint's huge (finite) offset places its tiles far away, without an overflow; steps past
    /// `f64` in all are refused, whichever sign they have.
    #[test]
    fn far_placements_are_bounded() {
        let a = placed(2, 3, &[joint(true, 1, 2, 0.0, 1e300)]).unwrap();
        assert!(
            offsets_of(&a)
                .iter()
                .all(|p| p.0.is_finite() && p.1.is_finite())
        );
        let far = |n, overlap| joint(true, n, n + 1, overlap, 0.0);
        for overlaps in [
            [-f64::MAX, -f64::MAX, 0.0],
            [-f64::MAX, -f64::MAX, f64::MAX],
        ] {
            let joints: Vec<Joint> = (1..).zip(overlaps).map(|(n, o)| far(n, o)).collect();
            let e = placed(4, 1, &joints).unwrap_err();
            assert!(e.to_string().contains("tile placement out of range"), "{e}");
        }
    }

    /// The most tiles and as many boundaries as an area may have, with a joint that contradicts
    /// each other one on every boundary: two short lists of offsets, no table of tiles.
    #[test]
    fn contradictory_joints_of_a_large_area_cost_a_sort() {
        let across = 1 << 20;
        let joints: Vec<Joint> = (1..across)
            .step_by(16)
            .flat_map(|n| [(n, 1e9), (n, -1e9), (n, 7.0)])
            .map(|(n, overlap)| joint(true, n, n + 1, overlap, 0.0))
            .collect();
        let a = placed(across, 4, &joints).unwrap();
        assert_eq!((a.columns.len(), a.rows.len()), (1 << 20, 4));
        // the median of the three, 993 px, on one boundary in 16; the mean on the others
        assert_eq!(a.columns[16].0 - a.columns[0].0, 993.0 + 15.0 * 990.0);
    }
}
