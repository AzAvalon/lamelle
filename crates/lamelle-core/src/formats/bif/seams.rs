//! How well the tiles of a BIF meet, measured from the pixels. Neighbouring tiles show the same
//! tissue where they overlap: the offset at which the two raw tiles match is what the difference
//! of their places should be, whatever the joints of the file say.
//!
//! `LAMELLE_BIF=<file> cargo test --profile ci -p lamelle-core --lib --all-features
//! bif::seams::seams_of_a_slide -- --ignored --nocapture` prints the table of any BIF.

use std::{collections::HashMap, ops::RangeInclusive, path::Path, thread};

use super::stitching::{Area, Joint, scan, tile_at, xml_text};
use crate::{
    api::{Engine, Location, Slide},
    core::{io::Blob, limits::Limits, source::Layout, task::block_on},
    formats::{
        drivers,
        tiff::{Tiff, tag},
    },
    local::{LocalBlob, LocalOptions},
};

/// Offsets tried around the mean advance, along the joint's axis and across it. The steps of
/// OS-2.bif are up to 38 pixels from their mean; a wider search finds no other seam.
const ALONG: i64 = 60;
const ACROSS: i64 = 16;
/// Pixels compared along the seam, in its middle.
const SEAM: i64 = 520;
/// Least overlap compared: a strip of fewer pixels matches anywhere.
const LEAST: i64 = 8;
/// A seam of less texture (standard deviation of the grey levels) or a weaker match
/// (correlation) tells nothing.
const TEXTURE: f64 = 9.0;
const MATCH: f64 = 0.9;
/// Every offset is tried on one line in `COARSE`, then those within `NEAR` of the best on all lines.
const COARSE: i64 = 8;
const NEAR: i64 = 2;

/// Column and row of two neighbouring tiles on the level-0 TIFF grid: tile 1, then the tile right of
/// it or above it.
type Pair = [(i64, i64); 2];

/// The seam between two neighbouring tiles.
struct Seam {
    horizontal: bool,
    tiles: Pair,
    /// From tile 1 to tile 2: as the pixels match, and as the slide places them.
    pixels: (f64, f64),
    placed: (f64, f64),
    /// The joint of the file between them, if it has a confidence.
    joint: Option<Joint>,
}

impl Seam {
    fn error(&self) -> f64 {
        let (x, y) = (self.placed.0 - self.pixels.0, self.placed.1 - self.pixels.1);
        (x * x + y * y).sqrt()
    }
}

/// The grey levels of a strip along a seam: `width` pixels across the seam, line after line.
struct Strip {
    width: usize,
    grey: Vec<u8>,
}

impl Strip {
    /// The rectangle of the raw tile grid; `turned`: its columns are the lines.
    fn read(raw: &Slide, (x, y): (i64, i64), (w, h): (i64, i64), turned: bool) -> Strip {
        let (wu, hu) = (w as usize, h as usize);
        let image = raw
            .read(crate::ReadRequest::at_level(0, x, y, w as u32, h as u32))
            .unwrap();
        let grey: Vec<u8> = image
            .as_bytes()
            .as_chunks::<3>()
            .0
            .iter()
            .map(|p| {
                ((u32::from(p[0]) * 299 + u32::from(p[1]) * 587 + u32::from(p[2]) * 114) / 1000)
                    as u8
            })
            .collect();
        if !turned {
            return Strip { width: wu, grey };
        }
        Strip {
            width: hu,
            grey: (0..wu * hu).map(|i| grey[(i % hu) * wu + i / hu]).collect(),
        }
    }

    fn line(&self, line: i64, from: usize, width: usize) -> &[u8] {
        &self.grey[line as usize * self.width + from..][..width]
    }

    fn texture(&self) -> f64 {
        let n = self.grey.len() as f64;
        let mean = self.grey.iter().map(|&g| f64::from(g)).sum::<f64>() / n;
        let square = self
            .grey
            .iter()
            .map(|&g| (f64::from(g) - mean).powi(2))
            .sum::<f64>();
        (square / n).sqrt()
    }
}

/// Correlation of the last `overlap` pixels of each line of `a` with the first ones of the line
/// `across` further in `b`, over one line in `step`.
fn correlation(a: &Strip, b: &Strip, overlap: i64, across: i64, step: i64) -> f64 {
    let width = overlap as usize;
    let (mut n, mut sa, mut sb, mut aa, mut bb, mut ab) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    for line in (ACROSS..ACROSS + SEAM).step_by(step as usize) {
        let pa = a.line(line, a.width - width, width);
        let pb = b.line(line + across, 0, width);
        let mut sums = [0u32; 5];
        for (&p, &q) in pa.iter().zip(pb) {
            let (p, q) = (u32::from(p), u32::from(q));
            sums[0] += p;
            sums[1] += q;
            sums[2] += p * p;
            sums[3] += q * q;
            sums[4] += p * q;
        }
        n += width as u64;
        for (total, sum) in [&mut sa, &mut sb, &mut aa, &mut bb, &mut ab]
            .into_iter()
            .zip(sums)
        {
            *total += u64::from(sum);
        }
    }
    let [n, sa, sb, aa, bb, ab] = [n, sa, sb, aa, bb, ab].map(|v| v as f64);
    let spread = (n * aa - sa * sa) * (n * bb - sb * sb);
    if spread > 0.0 {
        (n * ab - sa * sb) / spread.sqrt()
    } else {
        0.0
    }
}

/// The offset from the first tile's corner to the second's at which their pixels match best.
/// `tile` is the tile size, `advance` the mean advance along the axis.
fn match_pixels(
    raw: &Slide,
    tiles: [(i64, i64); 2],
    tile: (i64, i64),
    horizontal: bool,
    advance: f64,
) -> Option<(f64, f64)> {
    // the tile before the seam, left or above, and the one after it
    let (before, after) = if horizontal {
        (tiles[0], tiles[1])
    } else {
        (tiles[1], tiles[0])
    };
    let side = if horizontal { tile.0 } else { tile.1 };
    let length = if horizontal { tile.1 } else { tile.0 };
    let mean = side - advance.round() as i64;
    let (least, most) = ((mean - ALONG).max(LEAST), mean + ALONG);
    let first = (length - SEAM) / 2 - ACROSS;
    let lines = SEAM + 2 * ACROSS;
    let corner = |(c, r): (i64, i64)| (c * tile.0, r * tile.1);
    let ((bx, by), (ax, ay)) = (corner(before), corner(after));
    let (a, b) = if horizontal {
        (
            Strip::read(raw, (bx + tile.0 - most, by + first), (most, lines), false),
            Strip::read(raw, (ax, ay + first), (most, lines), false),
        )
    } else {
        (
            Strip::read(raw, (bx + first, by + tile.1 - most), (lines, most), true),
            Strip::read(raw, (ax + first, ay), (lines, most), true),
        )
    };
    if a.texture() < TEXTURE || b.texture() < TEXTURE {
        return None;
    }
    let best = |along: RangeInclusive<i64>, across: RangeInclusive<i64>, step: i64| {
        along
            .flat_map(|o| across.clone().map(move |k| (o, k)))
            .map(|(o, k)| (correlation(&a, &b, o, k, step), o, k))
            .max_by(|p, q| p.0.total_cmp(&q.0))
    };
    let (_, o, k) = best(least..=most, -ACROSS..=ACROSS, COARSE)?;
    let (score, overlap, across) = best(
        (o - NEAR).max(least)..=(o + NEAR).min(most),
        (k - NEAR).max(-ACROSS)..=(k + NEAR).min(ACROSS),
        1,
    )?;
    // the best match at the edge of what was tried is no match: a better one may lie past it
    if score < MATCH || overlap == least || overlap == most || across.abs() == ACROSS {
        return None;
    }
    // where the match peaks between whole offsets: the top of the parabola through three of them
    let peak = |before: f64, after: f64| {
        let bend = before - 2.0 * score + after;
        if bend < 0.0 {
            (before - after) / (2.0 * bend)
        } else {
            0.0
        }
    };
    let at = |o: i64, k: i64| correlation(&a, &b, overlap + o, across + k, 1);
    let overlap = overlap as f64 + peak(at(-1, 0), at(1, 0));
    // line l of the tile before shows what line l + across of the one after does
    let (along, across) = (
        side as f64 - overlap,
        -(across as f64 + peak(at(0, -1), at(0, 1))),
    );
    Some(if horizontal {
        (along, across)
    } else {
        (-across, -along)
    })
}

/// Every seam of the scanned areas of `path` whose pixels say how its tiles meet.
fn seams(path: &Path) -> Vec<Seam> {
    // neighbours are read one after the other: few tiles are worth keeping
    let engine = Engine::builder()
        .threads(2)
        .tile_cache(128 << 20)
        .build()
        .unwrap();
    let slide = engine.open(path).unwrap();
    // the same file as a plain grid: the tiles as stored
    let grid = drivers()
        .iter()
        .find(|d| d.info().name == "generic-tiff")
        .unwrap();
    let raw = block_on(engine.open_by(Location::Path(path.into()), &[*grid])).unwrap();
    let blob = LocalBlob::open(path, true, LocalOptions::default()).unwrap();
    let (xml, tile, columns) = block_on(level0(&blob));
    let found = scan(&xml, tile.0, tile.1).unwrap();
    let tile = (i64::from(tile.0), i64::from(tile.1));

    let Layout::Placed { items, .. } = &slide.state().desc.images[0].levels[0].layout else {
        panic!("{} is not stitched", path.display());
    };
    let place: HashMap<(i64, i64), (f64, f64)> = items
        .iter()
        .map(|i| {
            let chunk = i.chunk as i64;
            (
                (chunk % columns, chunk / columns),
                (i.dst.x as f64, i.dst.y as f64),
            )
        })
        .collect();

    let mut pairs = Vec::new();
    for (area, joints) in found.areas.iter().zip(&found.joints) {
        pairs.extend(neighbours(area, joints));
    }
    let cores = thread::available_parallelism().map_or(1, |n| n.get());
    let measure = |(horizontal, tiles, joint): &(bool, [(i64, i64); 2], Option<Joint>)| {
        let advance = if *horizontal {
            found.advance.0
        } else {
            found.advance.1
        };
        let pixels = match_pixels(&raw, *tiles, tile, *horizontal, advance)?;
        let [(x1, y1), (x2, y2)] = [place[&tiles[0]], place[&tiles[1]]];
        Some(Seam {
            horizontal: *horizontal,
            tiles: *tiles,
            pixels,
            placed: (x2 - x1, y2 - y1),
            joint: *joint,
        })
    };
    thread::scope(|s| {
        let workers: Vec<_> = (0..cores)
            .map(|n| {
                let pairs = &pairs;
                s.spawn(move || {
                    pairs
                        .iter()
                        .skip(n)
                        .step_by(cores)
                        .filter_map(measure)
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    })
}

/// The `<EncodeInfo>` text of the level-0 directory, its tile size and its columns of tiles.
async fn level0(blob: &dyn Blob) -> (String, (u32, u32), i64) {
    let tiff = Tiff::open(blob, &Limits::DEFAULT).await.unwrap().unwrap();
    for ifd in &tiff.ifds {
        let text = tiff
            .string(blob, ifd, tag::IMAGE_DESCRIPTION)
            .await
            .unwrap();
        if text.is_some_and(|t| t.starts_with("level=0 ")) {
            let xml = tiff.bytes(blob, ifd, tag::XMP).await.unwrap().unwrap();
            let number = |t| tiff.u64(ifd, t).unwrap() as u32;
            let tile = (number(tag::TILE_WIDTH), number(tag::TILE_LENGTH));
            return (
                xml_text(&xml),
                tile,
                i64::from(number(tag::IMAGE_WIDTH).div_ceil(tile.0)),
            );
        }
    }
    panic!("no level 0")
}

/// Every pair of neighbouring tiles of an area, on the TIFF grid, tile 1 left of or below tile 2,
/// with their joint.
fn neighbours(area: &Area, joints: &[Joint]) -> Vec<(bool, Pair, Option<Joint>)> {
    let mut known = HashMap::new();
    for j in joints.iter().filter(|j| j.confidence > 0.0) {
        let at = tile_at(j.tile1, area.across, area.down).unwrap();
        known.insert((j.horizontal, at), *j);
    }
    let mut out = Vec::new();
    for r in 0..area.down {
        for c in 0..area.across {
            let grid = |c: i64, r: i64| (area.start_col + c, area.start_row + r);
            if c + 1 < area.across {
                out.push((
                    true,
                    [grid(c, r), grid(c + 1, r)],
                    known.get(&(true, (c, r))).copied(),
                ));
            }
            if r > 0 {
                out.push((
                    false,
                    [grid(c, r), grid(c, r - 1)],
                    known.get(&(false, (c, r))).copied(),
                ));
            }
        }
    }
    out
}

/// The errors of some seams, in pixels: median, 95th percentile and largest, and the share of the
/// seams within 1.5 pixels.
#[derive(Debug)]
#[allow(dead_code, reason = "printed")]
struct Errors {
    seams: usize,
    median: f64,
    p95: f64,
    most: f64,
    near: f64,
}

fn errors<'a>(seams: impl Iterator<Item = &'a Seam>) -> Errors {
    let mut e: Vec<f64> = seams.map(Seam::error).collect();
    e.sort_by(f64::total_cmp);
    let at = |share: f64| {
        e.get(((e.len() as f64 * share) as usize).min(e.len().wrapping_sub(1)))
            .copied()
            .unwrap_or(0.0)
    };
    Errors {
        seams: e.len(),
        median: at(0.5),
        p95: at(0.95),
        most: at(1.0),
        near: e.iter().filter(|&&v| v <= 1.5).count() as f64 / e.len().max(1) as f64,
    }
}

fn table(seams: &[Seam]) {
    for (axis, horizontal) in [("left-right", true), ("up-down", false)] {
        let of = |joint: Option<bool>| {
            errors(seams.iter().filter(|s| {
                s.horizontal == horizontal && joint.is_none_or(|j| s.joint.is_some() == j)
            }))
        };
        println!("{axis}: {:.2?}", of(None));
        println!("  with a joint: {:.2?}", of(Some(true)));
        println!("  without: {:.2?}", of(Some(false)));
        let worst = seams
            .iter()
            .filter(|s| s.horizontal == horizontal)
            .max_by(|a, b| a.error().total_cmp(&b.error()));
        if let Some(s) = worst {
            println!("  largest between the tiles {:?}", s.tiles);
        }
    }
}

/// A tool, not a check: the table of the slide `LAMELLE_BIF`, nothing without it.
#[test]
#[ignore = "a tool: LAMELLE_BIF"]
fn seams_of_a_slide() {
    if let Some(path) = std::env::var_os("LAMELLE_BIF") {
        table(&seams(Path::new(&path)));
    }
}
