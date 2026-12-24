//! The level-0 `<EncodeInfo>` XML of a BIF: where each scanned area sits, and where each of its
//! tiles goes, from the joints the scanner measured between neighbours. The pixels follow each
//! joint (overlap and offset across it, within a pixel on every textured seam measured), not
//! their mean, which OpenSlide uses: its seams are a few pixels off on iScan slides (overlaps
//! of 100 to 124 pixels across, 92 or 132 down), up to 18 on DP 200 ones (0 or 24).

use crate::{
    core::{
        cursor::saturating_usize,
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
    /// Top-left of the area's first tile, level-0 pixels.
    pub(super) x: f64,
    pub(super) y: f64,
    /// Offset of each tile (row major) from the first one, level-0 pixels, when placed from
    /// its own joints; `None`: the mean advance.
    pub(super) placed: Option<Vec<(f64, f64)>>,
}

impl Area {
    /// Offset of tile (`col`, `row`) of the area from its first tile, level-0 pixels.
    pub(super) fn offset(&self, col: i64, row: i64, adv: (f64, f64)) -> (f64, f64) {
        match &self.placed {
            // a tile of the area (at most `MAX_TILES`); one outside it, if ever asked, is
            // placed on the grid as an area without joints places it
            Some(p) => p
                .get(saturating_usize(row * self.across + col))
                .copied()
                .unwrap_or((col as f64 * adv.0, row as f64 * adv.1)),
            None => (col as f64 * adv.0, row as f64 * adv.1),
        }
    }

    /// Right and bottom edge of the area from its first tile's corner, level-0 pixels.
    pub(super) fn extent(&self, adv: (f64, f64), tile: (u32, u32)) -> (f64, f64) {
        let (tw, th) = (f64::from(tile.0), f64::from(tile.1));
        match &self.placed {
            None => (
                (self.across - 1) as f64 * adv.0 + tw,
                (self.down - 1) as f64 * adv.1 + th,
            ),
            Some(p) => p.iter().fold((0f64, 0f64), |(r, b), &(x, y)| {
                (r.max(x + tw), b.max(y + th))
            }),
        }
    }

    /// Where a level of downsample `ds` paints the area, of extent `(w, h)` ([`Area::extent`]):
    /// its first tile at the stage position, its last tile's far edges, rounded outward.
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

/// Most tiles in all areas of a slide: real ones hold up to about 6 000 (a 115 055 x 76 369
/// level 0 of 1024 x 1360 tiles).
const MAX_TILES: i64 = 1 << 22;

/// What the level-0 `<EncodeInfo>` says, no tile placed yet.
pub(super) struct Scan {
    /// The scanned areas at their stage positions, Y pointing up.
    pub(super) areas: Vec<Area>,
    /// The joints of each area.
    pub(super) joints: Vec<Vec<Joint>>,
    /// The mean advance from a tile to the next, over the joints of every area.
    pub(super) advance: (f64, f64),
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
    let (mut tx, mut wx, mut ty, mut wy) = (0f64, 0f64, 0f64, 0f64);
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
                if horizontal {
                    tx += conf * -overlap;
                    wx += conf;
                } else {
                    ty += conf * -overlap;
                    wy += conf;
                }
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
            placed: None,
        });
    }
    let adv_x = f64::from(tw) + if wx > 0.0 { tx / wx } else { 0.0 };
    let adv_y = f64::from(th) + if wy > 0.0 { ty / wy } else { 0.0 };
    // overlaps are a few pixels: reads plan one tile per advance, so a tiny (or NaN) one would
    // plan millions
    let (tw_f, th_f) = (f64::from(tw), f64::from(th));
    if !((tw_f / 2.0..=tw_f * 2.0).contains(&adv_x) && (th_f / 2.0..=th_f * 2.0).contains(&adv_y)) {
        return Err(damaged(format!(
            "BIF: tile advance {adv_x}x{adv_y} for {tw}x{th} tiles"
        )));
    }
    Ok(Scan {
        areas,
        joints,
        advance: (adv_x, adv_y),
        left,
    })
}

/// Areas and mean advances from the level-0 `<EncodeInfo>`.
pub(super) fn stitching(xml: &str, tw: u32, th: u32) -> Result<(Vec<Area>, (f64, f64))> {
    let Scan {
        mut areas,
        joints,
        advance: (adv_x, adv_y),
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
        place(a, j, (adv_x, adv_y), (tw, th))?;
    }
    // tiles placed left of their area's stage position: move every area right
    let min_x = areas.iter().map(|a| a.x).fold(0f64, f64::min);
    for a in &mut areas {
        a.x -= min_x;
    }
    // stage Y points up: flip so the topmost area starts at 0
    let heights: Vec<f64> = areas
        .iter()
        .map(|a| a.extent((adv_x, adv_y), (tw, th)).1 as i64 as f64)
        .collect();
    let top = areas
        .iter()
        .zip(&heights)
        .map(|(a, h)| a.y + h)
        .fold(0f64, f64::max);
    for (a, h) in areas.iter_mut().zip(&heights) {
        a.y = top - a.y - h;
    }
    Ok((areas, (adv_x, adv_y)))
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

/// Places each tile of the area from its joints. A row is chained from its first tile, each tile
/// after the one on its left by their joint; then each row hangs from the row above by its most
/// confident vertical joint. Where a joint is missing or has no confidence: the mean step of
/// the same column (row) boundary over the other rows (columns), else the mean advance; no
/// offset across.
fn place(a: &mut Area, joints: &[Joint], adv: (f64, f64), tile: (u32, u32)) -> Result<()> {
    let (across, down) = (a.across, a.down);
    // at most `MAX_TILES` tiles (checked when parsed): every index fits `usize`, and one that
    // did not would saturate into a bounds panic, never wrap onto another tile
    let n = saturating_usize(across * down);
    let at = |c: i64, r: i64| saturating_usize(r * across + c);
    // per tile: its offset from the tile on its left / above, and the joint's confidence
    let mut from_left: Vec<Option<(f64, f64)>> = vec![None; n];
    let mut from_above: Vec<Option<(f64, f64, f64)>> = vec![None; n];
    for j in joints {
        let ((c1, r1), (c2, r2)) = (
            tile_at(j.tile1, across, down)?,
            tile_at(j.tile2, across, down)?,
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
            from_left[at(c2, r2)] = Some((f64::from(tile.0) - j.overlap, -j.cross));
        } else {
            // the tile above (2) sits `cross` pixels right of the one below (1)
            from_above[at(c1, r1)] = Some((-j.cross, f64::from(tile.1) - j.overlap, j.confidence));
        }
    }
    let mean = |v: &mut dyn Iterator<Item = f64>, default: f64| {
        let (sum, count) = v.fold((0.0, 0u32), |(s, k), x| (s + x, k + 1));
        if count > 0 {
            sum / f64::from(count)
        } else {
            default
        }
    };
    let col_step: Vec<f64> = (0..across)
        .map(|c| {
            mean(
                &mut (0..down).filter_map(|r| from_left[at(c, r)].map(|s| s.0)),
                adv.0,
            )
        })
        .collect();
    let row_step: Vec<f64> = (0..down)
        .map(|r| {
            mean(
                &mut (0..across).filter_map(|c| from_above[at(c, r)].map(|s| s.1)),
                adv.1,
            )
        })
        .collect();
    let mut placed = vec![(0f64, 0f64); n];
    for r in 0..down {
        // the row from its first tile
        let mut row = vec![(0f64, 0f64); saturating_usize(across)];
        for c in 1..across {
            let ci = saturating_usize(c);
            let (dx, dy) = from_left[at(c, r)].unwrap_or((col_step[ci], 0.0));
            let p = row[ci - 1];
            row[ci] = (p.0 + dx, p.1 + dy);
        }
        // its origin: from the row above through the most confident vertical joint
        let origin = if r == 0 {
            (0.0, 0.0)
        } else {
            let best = (0..across)
                .filter_map(|c| from_above[at(c, r)].map(|j| (c, j)))
                .max_by(|a, b| a.1.2.total_cmp(&b.1.2));
            match best {
                Some((c, (dx, dy, _))) => {
                    let above = placed[at(c, r - 1)];
                    let rel = row[saturating_usize(c)];
                    (above.0 + dx - rel.0, above.1 + dy - rel.1)
                }
                None => {
                    let above = placed[at(0, r - 1)];
                    (above.0, above.1 + row_step[saturating_usize(r)])
                }
            }
        };
        for c in 0..across {
            let p = row[saturating_usize(c)];
            placed[at(c, r)] = (origin.0 + p.0, origin.1 + p.1);
        }
    }
    // no tile left of or above the area's corner; the first tile keeps its stage position
    let min_x = placed.iter().map(|p| p.0).fold(0f64, f64::min);
    let min_y = placed.iter().map(|p| p.1).fold(0f64, f64::min);
    for p in &mut placed {
        *p = (p.0 - min_x, p.1 - min_y);
    }
    a.x += min_x;
    // how far a tile sits from the mean advance's lattice: an infinite distance (a joint's
    // offset past `f64`) is refused
    let mut far = (0f64, 0f64);
    for r in 0..down {
        for c in 0..across {
            let (x, y) = placed[at(c, r)];
            far.0 = far.0.max((x - c as f64 * adv.0).abs());
            far.1 = far.1.max((y - r as f64 * adv.1).abs());
        }
    }
    if !(far.0.is_finite() && far.1.is_finite()) {
        return Err(damaged("BIF: tile placement out of range"));
    }
    a.placed = Some(placed);
    Ok(())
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

    #[test]
    fn tiles_follow_their_own_joints() {
        let area = || Area {
            start_col: 0,
            start_row: 0,
            across: 3,
            down: 2,
            x: 0.0,
            y: 0.0,
            placed: None,
        };
        let (adv, tile) = ((1000.0, 990.0), (1000, 1000));
        // bottom row: tiles 1 2 3; top row: tiles 6 5 4. Bottom: 24 px between 1 and 2, tile 2
        // 2 px higher; none between 2 and 3. Top: 4 px between 5 and 4; nothing between 6 and
        // 5. Up: tile 6 above tile 1 by 10 px of overlap, 3 px to the right.
        let joints = [
            joint(true, 1, 2, 24.0, 2.0),
            joint(true, 2, 3, 0.0, 0.0),
            joint(true, 5, 4, 4.0, 0.0),
            joint(false, 1, 6, 10.0, 3.0),
        ];
        let mut a = area();
        place(&mut a, &joints, adv, tile).unwrap();
        let p = a.placed.as_ref().unwrap();
        // top row (row 0): 6, then 5 by the mean step of that column boundary over the rows
        // (976, from the bottom row), then 4 by its joint (996); 3 px right of the corner, as
        // the bottom row hangs 3 px left of it
        assert_eq!(&p[..3], [(3.0, 0.0), (979.0, 0.0), (1975.0, 0.0)]);
        // bottom row hangs from tile 6 by the vertical joint: 990 below, 3 to the left; then
        // 976 right and 2 up
        assert_eq!(&p[3..], [(0.0, 990.0), (976.0, 988.0), (1976.0, 988.0)]);
        // the area's corner moves 3 px left, so that tile 6 keeps its stage position
        assert_eq!(a.x, -3.0);
        assert_eq!(a.extent(adv, tile), (2976.0, 1990.0));
        // a joint between tiles that do not touch
        assert!(place(&mut area(), &[joint(true, 1, 3, 0.0, 0.0)], adv, tile).is_err());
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
        let (areas, adv) = stitching(&xml, 1000, 1000).unwrap();
        assert_eq!((areas.len(), adv), (1, (1000.0, 1000.0)));
    }

    /// No area: the tile size is the advance; areas not scanned are left out.
    #[test]
    fn stitching_without_areas() {
        let (areas, adv) = stitching("<EncodeInfo/>", 1024, 1360).unwrap();
        assert!(areas.is_empty());
        assert_eq!(adv, (1024.0, 1360.0));
        let xml = encode_info(
            &[("AOIScanned=\" 0 \" NumCols=\"0\" NumRows=\"0\"", "")],
            &["OriginX=\"1\""],
        );
        let (areas, adv) = stitching(&xml, 1024, 1360).unwrap();
        assert!(areas.is_empty());
        assert_eq!(adv, (1024.0, 1360.0));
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
        let (areas, adv) = stitching(&xml, 1000, 1000).unwrap();
        assert_eq!(adv, (1000.0, 1000.0));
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
        let (areas, _) = stitching(&xml, 1000, 1000).unwrap();
        let got: Vec<_> = areas.iter().map(|a| (a.x, a.y)).collect();
        assert_eq!(got, [(3000.0, 5000.0), (0.0, 0.0)]);
        assert_eq!(
            areas[0].placed.as_deref(),
            Some(&[(0.0, 0.0), (976.0, 0.0)][..])
        );
    }

    /// The mean advance weighs each joint by its confidence: joints of no or negative
    /// confidence, left out of the placement, are left out of the mean too.
    #[test]
    fn mean_advance_ignores_joints_without_confidence() {
        let joints = right(1, 2, 10.0, 100.0) + &right(2, 3, 900.0, -50.0);
        let xml = encode_info(
            &[(
                "NumCols=\"3\" NumRows=\"1\" Pos-X=\"0\" Pos-Y=\"0\"",
                &joints,
            )],
            &[ORIGIN],
        );
        let (areas, adv) = stitching(&xml, 1000, 1000).unwrap();
        // the joint of negative confidence has no weight: the mean is the first joint's 990
        assert_eq!(adv, (990.0, 1000.0));
        // the placement does ignore it: tile 3 at the mean step of its column boundary
        assert_eq!(
            areas[0].placed.as_deref(),
            Some(&[(0.0, 0.0), (990.0, 0.0), (990.0 + adv.0, 0.0)][..])
        );
    }

    fn area(across: i64, down: i64, placed: Option<Vec<(f64, f64)>>) -> Area {
        Area {
            start_col: 0,
            start_row: 0,
            across,
            down,
            x: 10.5,
            y: -3.2,
            placed,
        }
    }

    /// Offsets, extents and painted rectangles of an area, on the mean lattice and placed.
    #[test]
    fn area_geometry() {
        let (adv, tile) = ((900.0, 1000.0), (1000, 1000));
        let a = area(2, 1, None);
        assert_eq!(a.offset(1, 0, adv), (900.0, 0.0));
        assert_eq!(a.extent(adv, tile), (1900.0, 1000.0));
        assert_eq!(
            a.rect(a.extent(adv, tile), 2.0),
            Region {
                x: 5,
                y: -2,
                width: 951,
                height: 501
            }
        );
        assert_eq!(
            a.rect(a.extent(adv, tile), 1.0),
            Region {
                x: 10,
                y: -4,
                width: 1901,
                height: 1001
            }
        );
        let p = area(2, 1, Some(vec![(0.0, 0.0), (950.0, 3.0)]));
        assert_eq!(p.offset(1, 0, adv), (950.0, 3.0));
        assert_eq!(p.extent(adv, tile), (1950.0, 1003.0));
        // the placed extent starts from the area's corner even if no tile sits there
        let q = area(1, 1, Some(vec![(-5.0, -5.0)]));
        assert_eq!(q.extent(adv, tile), (995.0, 995.0));
    }

    /// A joint's huge (finite) cross offset places its tile far away, without an overflow; an
    /// infinite overlap is refused.
    #[test]
    fn far_placements_are_bounded() {
        let far = Joint {
            horizontal: true,
            tile1: 1,
            tile2: 2,
            overlap: 0.0,
            cross: 1e300,
            confidence: 1.0,
        };
        let mut a = area(2, 3, None);
        place(&mut a, &[far], (990.0, 980.0), (1000, 1000)).unwrap();
        let placed = a.placed.as_deref().unwrap();
        assert!(placed.iter().all(|p| p.0.is_finite() && p.1.is_finite()));
        let inf = Joint {
            overlap: f64::NEG_INFINITY,
            ..far
        };
        let e = place(&mut area(2, 3, None), &[inf], (990.0, 980.0), (1000, 1000)).unwrap_err();
        assert!(e.to_string().contains("tile placement out of range"), "{e}");
    }

    /// An area without joints sits on the mean lattice.
    #[test]
    fn placement_without_joints() {
        let mut a = area(3, 2, None);
        place(&mut a, &[], (990.0, 980.0), (1000, 1000)).unwrap();
        assert_eq!(
            a.placed.as_deref(),
            Some(
                &[
                    (0.0, 0.0),
                    (990.0, 0.0),
                    (1980.0, 0.0),
                    (0.0, 980.0),
                    (990.0, 980.0),
                    (1980.0, 980.0)
                ][..]
            )
        );
        assert_eq!(a.x, 10.5);
        // a vertical joint between tiles not one above the other
        let up = Joint {
            horizontal: false,
            tile1: 1,
            tile2: 5,
            overlap: 0.0,
            cross: 0.0,
            confidence: 1.0,
        };
        let e = place(&mut area(3, 2, None), &[up], (990.0, 980.0), (1000, 1000)).unwrap_err();
        assert_eq!(
            e.to_string(),
            damaged("BIF: joint of tiles 1 and 5 not between neighbours").to_string()
        );
    }
}
