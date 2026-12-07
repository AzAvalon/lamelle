//! The same-image check: before another library is timed on a slide, it must read the same
//! image as lamelle. A library that picks another level (or another image of the file) for a
//! downsample does different work, and its numbers would not compare with lamelle's.
//!
//! Two checks, on the reads a workload plans on each library's levels:
//!
//! 1. Geometry, on every planned read: both libraries read the same rectangle of the same level
//!    (the same index in both level lists), whatever size each gives it, or levels of the same
//!    size within
//!    [`SIDE_TOLERANCE`] (libraries round partial tiles and overlaps differently: OpenSlide's BIF
//!    level 1 is 57472 px wide, lamelle's 57528; fastslide's BIF level 7 is 677 px wide,
//!    lamelle's 899).
//! 2. Pixels, on [`SAMPLE`] reads of at least 32 x 32 px spread over the plan (more, up to 64,
//!    until one has detail; when none of the plan's reads has detail, a grid of 512 px reads over
//!    each level it reads, until one has: comparability is about the level, not the scenario's
//!    window), at least one of them with detail (its [`BLOCK`] px block means spread by more than [`MIN_DETAIL`]): the
//!    two libraries' RGB, cut into [`BLOCK`] px blocks, have block means at most
//!    [`MAX_MEAN_DIFF`] apart on average (per channel, 0-255), at their best alignment. The
//!    alignment is searched within [`MAX_SHIFT`] px each way, widened by the difference of the
//!    two levels' sides (at most [`MAX_DRIFT`] more): first every 8 px on images reduced 8
//!    times, then every 2 px and every pixel around the best.
//!
//! Block means let JPEG decoders disagree (IDCT and chroma upsampling: 1 or 2 levels on single
//! pixels, about 0 on a block) and OpenSlide resample fractional tile positions (MIRAX, BIF).
//! The alignment lets two libraries place the same level a few pixels apart, or drift apart over
//! a level they size differently (OpenSlide's BIF levels: tens of pixels). Measured on the
//! OpenSlide test slides: at most 2.7 for OpenSlide and 1.0 for fastslide. Another image or
//! another level differs by tens, and a read with detail is required so that two blank reads
//! cannot pass for the same image. The largest single difference is reported, never judged.
//!
//! A cell that fails is "not comparable": it is not timed, and it is left out of every ratio.
//! Known case: a strip TIFF without a resolution, where fastslide 0.8.6 lists a separate
//! 500 x 300 image as level 4 and reads it at downsample 16, while lamelle reads its 750 x 500
//! last level.

use crate::{Backend, Region};

/// Largest mean absolute difference between the block means ([`BLOCK`] px blocks, per channel)
/// of two reads of the same region, at their best alignment.
pub const MAX_MEAN_DIFF: f64 = 8.0;

/// Side of the blocks whose means are compared.
pub const BLOCK: usize = 16;

/// Largest offset, in pixels each way, between two libraries' placements of the same region.
pub const MAX_SHIFT: i64 = 32;

/// Most the search widens past [`MAX_SHIFT`] for levels of different sizes.
pub const MAX_DRIFT: i64 = 128;

/// Largest relative difference between the sides of the levels two libraries read.
pub const SIDE_TOLERANCE: f64 = 0.01;

/// Most reads whose pixels are compared, spread over the plan.
pub const SAMPLE: usize = 6;

/// A read has detail when the standard deviation of its block means (per channel, 0-255) is
/// above this: background and blank areas are below it.
pub const MIN_DETAIL: f64 = 3.0;

/// Most reads compared while looking for one with detail.
const MAX_READS: usize = 64;

/// When no read of the scenario shows detail: a grid of `GRID` x `GRID` reads of `GRID_READ` px
/// over each level the plan reads, stopping at the first with detail.
const GRID: u64 = 8;
const GRID_READ: u64 = 512;

/// Reduction of the coarse alignment search.
const COARSE: usize = 8;

/// What the check compared: the number of reads checked for geometry and for pixels, and the
/// largest differences seen.
#[derive(Clone, Debug, PartialEq)]
pub struct Same {
    pub geometry_checked: usize,
    pub pixels_checked: usize,
    /// Reads compared that have detail ([`MIN_DETAIL`]).
    pub detailed: usize,
    /// The most detail of a read compared (the spread of its block means).
    pub most_detail: f64,
    /// The largest block-mean difference of a read, at its best alignment.
    pub worst_mean_diff: f64,
    /// The largest single byte difference, unaligned (reported only).
    pub worst_max_diff: u8,
    pub worst_at: String,
}

fn close(a: u64, b: u64) -> bool {
    a.abs_diff(b) as f64 <= SIDE_TOLERANCE * a.max(b) as f64
}

/// An RGB image of `w` x `h` pixels.
struct Rgb<'a> {
    px: &'a [u8],
    w: usize,
    h: usize,
}

/// `img` reduced `f` times each way (means of `f` x `f` pixels, the last partial ones left out).
fn reduce(img: &Rgb, f: usize) -> (Vec<u8>, usize, usize) {
    let (w, h) = (img.w / f, img.h / f);
    let mut out = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            for c in 0..3 {
                let sum: u32 = (0..f)
                    .flat_map(|j| (0..f).map(move |i| ((y * f + j) * img.w + x * f + i) * 3 + c))
                    .map(|k| u32::from(img.px[k]))
                    .sum();
                out[(y * w + x) * 3 + c] = (sum / (f * f) as u32) as u8;
            }
        }
    }
    (out, w, h)
}

/// The mean over `block` px blocks and channels of |mean of `a` - mean of `b`|, `a` moved by
/// (`dx`, `dy`) against `b` (`a`'s pixel (x + dx, y + dy) beside `b`'s (x, y)); `None` when they
/// overlap by less than two blocks each way.
fn block_diff(a: &Rgb, b: &Rgb, dx: i64, dy: i64, block: usize) -> Option<f64> {
    // b's pixels with a counterpart in a
    let x0 = (-dx).max(0) as usize;
    let y0 = (-dy).max(0) as usize;
    let x1 = (b.w as i64).min(a.w as i64 - dx).max(0) as usize;
    let y1 = (b.h as i64).min(a.h as i64 - dy).max(0) as usize;
    if x1 < x0 + 2 * block || y1 < y0 + 2 * block {
        return None;
    }
    let (bw, bh) = ((x1 - x0).div_ceil(block), (y1 - y0).div_ceil(block));
    let mut sums = vec![[0i64; 3]; bw * bh];
    let mut counts = vec![0i64; bw * bh];
    for y in y0..y1 {
        let ya = (y as i64 + dy) as usize;
        let row = ((y - y0) / block) * bw;
        for x in x0..x1 {
            let xa = (x as i64 + dx) as usize;
            let (i, j) = ((ya * a.w + xa) * 3, (y * b.w + x) * 3);
            let k = row + (x - x0) / block;
            for (c, sum) in sums[k].iter_mut().enumerate() {
                *sum += i64::from(a.px[i + c]) - i64::from(b.px[j + c]);
            }
            counts[k] += 1;
        }
    }
    let total: f64 = sums
        .iter()
        .zip(&counts)
        .map(|(s, &n)| s.iter().map(|v| (*v as f64 / n as f64).abs()).sum::<f64>())
        .sum();
    Some(total / (3 * sums.len()) as f64)
}

/// The standard deviation of the [`BLOCK`] px block means of `img` (per channel, averaged).
fn detail(img: &Rgb) -> f64 {
    let (bw, bh) = (img.w / BLOCK, img.h / BLOCK);
    if bw == 0 || bh == 0 {
        return 0.0;
    }
    let (reduced, ..) = reduce(img, BLOCK);
    (0..3)
        .map(|c| {
            let v: Vec<f64> = (0..bw * bh)
                .map(|k| f64::from(reduced[k * 3 + c]))
                .collect();
            let m = v.iter().sum::<f64>() / v.len() as f64;
            (v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / v.len() as f64).sqrt()
        })
        .sum::<f64>()
        / 3.0
}

/// [`block_diff`] at the best shift within `rx` x `ry` px each way: every [`COARSE`] px on both
/// images reduced [`COARSE`] times, then every 2 px within [`COARSE`] px of the best, then every
/// pixel within 1 px; (difference, dx, dy). `None` when the reads are too small to compare.
fn best_alignment(a: &Rgb, b: &Rgb, rx: i64, ry: i64) -> Option<(f64, i64, i64)> {
    // ties (a uniform background matches at every shift): the smallest shift
    let better = |d: f64, dx: i64, dy: i64, best: &Option<(f64, i64, i64)>| {
        best.is_none_or(|(b, bx, by)| {
            d < b - 1e-9 || (d <= b + 1e-9 && dx.abs() + dy.abs() < bx.abs() + by.abs())
        })
    };
    let (ra, aw, ah) = reduce(a, COARSE);
    let (rb, bw, bh) = reduce(b, COARSE);
    let (ra, rb) = (
        Rgb {
            px: &ra,
            w: aw,
            h: ah,
        },
        Rgb {
            px: &rb,
            w: bw,
            h: bh,
        },
    );
    let (cx, cy) = (rx / COARSE as i64, ry / COARSE as i64);
    let mut coarse: Option<(f64, i64, i64)> = None;
    for dy in -cy..=cy {
        for dx in -cx..=cx {
            if let Some(d) = block_diff(&ra, &rb, dx, dy, BLOCK / COARSE)
                && better(d, dx, dy, &coarse)
            {
                coarse = Some((d, dx, dy));
            }
        }
    }
    let (_, cx, cy) = coarse.unwrap_or((0.0, 0, 0));
    let mut best: Option<(f64, i64, i64)> = None;
    let fine = |dx: i64, dy: i64, best: &mut Option<(f64, i64, i64)>| {
        if dx.abs() <= rx
            && dy.abs() <= ry
            && let Some(d) = block_diff(a, b, dx, dy, BLOCK)
            && better(d, dx, dy, best)
        {
            *best = Some((d, dx, dy));
        }
    };
    let c = COARSE as i64;
    for dy in (-c..=c).step_by(2) {
        for dx in (-c..=c).step_by(2) {
            fine(cx * c + dx, cy * c + dy, &mut best);
        }
    }
    fine(0, 0, &mut best);
    let (_, fx, fy) = best?;
    for dy in -1..=1 {
        for dx in -1..=1 {
            fine(fx + dx, fy + dy, &mut best);
        }
    }
    best
}

fn at(r: &Region, w: u64, h: u64) -> String {
    format!("L{} ({w}x{h}) ({}, {}) {}x{}", r.level, r.x, r.y, r.w, r.h)
}

/// Checks that `ours` reads the same image as `lamelle`: `plan` is the reads planned on
/// `ours`'s levels, `lamelle_plan` the same workload on lamelle's levels. `Err`: why the two
/// are not comparable.
pub fn check(
    ours: &dyn Backend,
    lamelle: &dyn Backend,
    plan: &[Region],
    lamelle_plan: &[Region],
    sample: usize,
) -> Result<Same, String> {
    let name = ours.library().name();
    if plan.len() != lamelle_plan.len() {
        return Err(format!(
            "{name} plans {} reads, lamelle {}",
            plan.len(),
            lamelle_plan.len()
        ));
    }
    if plan.is_empty() {
        return Err("no read planned".into());
    }
    let (levels, lamelle_levels) = (ours.levels(), lamelle.levels());
    let size = |levels: &[crate::LevelInfo], r: &Region| {
        levels
            .get(r.level as usize)
            .map(|l| (l.width, l.height))
            .ok_or_else(|| format!("level {} out of {}", r.level, levels.len()))
    };
    for (o, l) in plan.iter().zip(lamelle_plan) {
        let (ow, oh) = size(&levels, o).map_err(|e| format!("{name}: {e}"))?;
        let (lw, lh) = size(&lamelle_levels, l).map_err(|e| format!("lamelle: {e}"))?;
        // the same level of the file (its index in both) read with the same rectangle reads the
        // same image even when the libraries size the level differently (BIF's last levels:
        // fastslide 677 px wide, lamelle 899): the pixels decide below. A rectangle clipped
        // differently means one library's level covers less of the slide (CZI: fastslide's level
        // 4 is one scene, 707 px wide, lamelle's every scene, 3135 px), so the level must then
        // have the same size, as must a level of another index.
        let same_read = o.level == l.level && (o.x, o.y, o.w, o.h) == (l.x, l.y, l.w, l.h);
        if !same_read && (!close(ow, lw) || !close(oh, lh)) {
            return Err(format!(
                "{name} reads {} where lamelle reads {}",
                at(o, ow, oh),
                at(l, lw, lh)
            ));
        }
    }
    // the reads compared: at least 2 x 2 blocks (edge reads can be a few pixels wide), spread
    // over the plan; past `sample`, more reads only until one has detail
    let big = |r: &Region| r.w as usize >= 2 * BLOCK && r.h as usize >= 2 * BLOCK;
    let pairs: Vec<_> = plan
        .iter()
        .zip(lamelle_plan)
        .filter(|(o, l)| big(o) && big(l))
        .collect();
    if pairs.is_empty() {
        return Err(format!(
            "no read of at least {0}x{0} px to compare pixels on",
            2 * BLOCK
        ));
    }
    // spread over the whole plan from the first read on (a low-discrepancy order: the k-th
    // read at the fraction k x 0.618... of the plan), so that any prefix samples all of it
    let n = pairs.len();
    let mut seen = vec![false; n];
    let mut order = Vec::new();
    for k in 0..4 * n {
        let i = ((k as f64 * 0.618_033_988_75).fract() * n as f64) as usize;
        if !seen[i.min(n - 1)] {
            seen[i.min(n - 1)] = true;
            order.push(i.min(n - 1));
        }
    }
    order.extend((0..n).filter(|&i| !seen[i]));
    let mut same = Same {
        geometry_checked: plan.len(),
        pixels_checked: 0,
        detailed: 0,
        most_detail: 0.0,
        worst_mean_diff: 0.0,
        worst_max_diff: 0,
        worst_at: String::new(),
    };
    // one read of each library compared, its result added to `same`
    let compare = |o: &Region, l: &Region, same: &mut Same| -> Result<(), String> {
        let a = ours
            .try_read_rgb(o)
            .map_err(|e| format!("{name} read: {e}"))?;
        let b = lamelle
            .try_read_rgb(l)
            .map_err(|e| format!("lamelle read: {e}"))?;
        let (w, h) = size(&levels, o)?;
        let a = Rgb {
            px: &a,
            w: o.w as usize,
            h: o.h as usize,
        };
        let b = Rgb {
            px: &b,
            w: l.w as usize,
            h: l.h as usize,
        };
        if a.px.len() != a.w * a.h * 3 || b.px.len() != b.w * b.h * 3 {
            return Err(format!(
                "{name} returns {} bytes for {}, lamelle {} for {}x{}",
                a.px.len(),
                at(o, w, h),
                b.px.len(),
                b.w,
                b.h
            ));
        }
        let max = (0..a.h.min(b.h))
            .flat_map(|y| (0..a.w.min(b.w) * 3).map(move |i| (y, i)))
            .map(|(y, i)| a.px[y * a.w * 3 + i].abs_diff(b.px[y * b.w * 3 + i]))
            .max()
            .unwrap_or(0);
        // the search reaches past MAX_SHIFT by the difference of the level sides: libraries
        // that size a level differently (overlaps) drift apart over it
        let (lw0, lh0) = size(&lamelle_levels, l)?;
        let rx = MAX_SHIFT + (w.abs_diff(lw0) as i64).min(MAX_DRIFT);
        let ry = MAX_SHIFT + (h.abs_diff(lh0) as i64).min(MAX_DRIFT);
        let (mean, dx, dy) = best_alignment(&a, &b, rx, ry).ok_or_else(|| {
            format!(
                "{name} read {} too small to compare with lamelle's",
                at(o, w, h)
            )
        })?;
        same.pixels_checked += 1;
        let d = detail(&b);
        same.most_detail = same.most_detail.max(d);
        if d > MIN_DETAIL {
            same.detailed += 1;
        }
        same.worst_max_diff = same.worst_max_diff.max(max);
        if mean >= same.worst_mean_diff {
            same.worst_mean_diff = mean;
            same.worst_at = format!("{} shifted ({dx}, {dy})", at(o, w, h));
        }
        if mean > MAX_MEAN_DIFF {
            return Err(format!(
                "{name} pixels differ from lamelle's at {}: mean difference {mean:.1} between {BLOCK} px block means, best within {rx} x {ry} px (at most {MAX_MEAN_DIFF})",
                at(o, w, h)
            ));
        }
        Ok(())
    };
    for (n, k) in order.into_iter().enumerate() {
        if n >= MAX_READS || (same.pixels_checked >= sample && same.detailed > 0) {
            break;
        }
        let (o, l) = pairs[k];
        compare(o, l, &mut same)?;
    }
    // no read of the scenario shows detail (its window is blank): comparability is about the
    // level, so reads elsewhere on the same levels, a coarse grid of each level the plan reads,
    // until one shows detail
    let mut levels_read: Vec<(u32, u32)> = Vec::new();
    for (o, l) in &pairs {
        if !levels_read.contains(&(o.level, l.level)) {
            levels_read.push((o.level, l.level));
        }
    }
    for (ol, ll) in levels_read {
        if same.detailed > 0 {
            break;
        }
        let (o_info, l_info) = (levels[ol as usize], lamelle_levels[ll as usize]);
        let (lw, lh) = (
            o_info.width.min(l_info.width),
            o_info.height.min(l_info.height),
        );
        let side = GRID_READ.min(lw).min(lh);
        if side < 2 * BLOCK as u64 {
            continue;
        }
        let at_level = |level: u32, info: crate::LevelInfo, x: i64, y: i64| Region {
            level,
            x0: (x as f64 * info.downsample) as i64,
            y0: (y as f64 * info.downsample) as i64,
            x,
            y,
            w: side as u32,
            h: side as u32,
            dz: None,
        };
        'grid: for gy in 0..GRID {
            for gx in 0..GRID {
                let x = ((lw - side) * (2 * gx + 1) / (2 * GRID)) as i64;
                let y = ((lh - side) * (2 * gy + 1) / (2 * GRID)) as i64;
                // a blank read is skipped before the alignment search (the most of the time)
                let l_read = at_level(ll, l_info, x, y);
                let b = lamelle
                    .try_read_rgb(&l_read)
                    .map_err(|e| format!("lamelle read: {e}"))?;
                let d = detail(&Rgb {
                    px: &b,
                    w: side as usize,
                    h: side as usize,
                });
                same.most_detail = same.most_detail.max(d);
                if d <= MIN_DETAIL {
                    continue;
                }
                compare(&at_level(ol, o_info, x, y), &l_read, &mut same)?;
                if same.detailed > 0 {
                    break 'grid;
                }
            }
        }
    }
    if same.detailed == 0 {
        return Err(format!(
            "none of the {} reads compared has detail, on the scenario's reads nor across the levels it reads (blank or background; most {:.1}, at least {MIN_DETAIL}): nothing shows it is the same image",
            same.pixels_checked, same.most_detail
        ));
    }
    Ok(same)
}

#[cfg(test)]
mod tests {
    use super::{MAX_MEAN_DIFF, SAMPLE, check};
    use crate::{Backend, LevelInfo, Library, Region, dz_region};

    /// A slide of synthetic levels: the pixel at (x, y) of level `l` is `px(l, x, y)`.
    struct Fake {
        library: Library,
        levels: Vec<LevelInfo>,
        px: fn(u32, i64, i64) -> [u8; 3],
    }

    impl Backend for Fake {
        fn library(&self) -> Library {
            self.library
        }
        fn levels(&self) -> Vec<LevelInfo> {
            self.levels.clone()
        }
        fn mpp(&self) -> Option<f64> {
            None
        }
        fn try_read(&self, r: &Region) -> Result<usize, String> {
            Ok(r.w as usize * r.h as usize * 3)
        }
        fn try_read_rgb(&self, r: &Region) -> Result<Vec<u8>, String> {
            if r.x < 0 {
                return Err("outside".into());
            }
            Ok((0..i64::from(r.h))
                .flat_map(|y| (0..i64::from(r.w)).map(move |x| (x, y)))
                .flat_map(|(x, y)| (self.px)(r.level, r.x + x, r.y + y))
                .collect())
        }
    }

    fn level(width: u64, height: u64, downsample: f64) -> LevelInfo {
        LevelInfo {
            width,
            height,
            downsample,
        }
    }

    /// The pyramid of `rgb_pyramid_deflate.tif` as lamelle lists it: 6000 x 4000 halved down to
    /// 750 x 500.
    fn strip_pyramid() -> Vec<LevelInfo> {
        vec![
            level(6000, 4000, 1.0),
            level(3000, 2000, 2.0),
            level(1500, 1000, 4.0),
            level(750, 500, 8.0),
        ]
    }

    /// An image: a gradient with some texture, the same on every level.
    fn image(_: u32, x: i64, y: i64) -> [u8; 3] {
        [
            (x % 256) as u8,
            (y % 256) as u8,
            ((x * 7 + y * 13) % 251) as u8,
        ]
    }

    /// The same image through another JPEG decoder: every byte 0 to 2 levels off.
    fn image_other_decoder(l: u32, x: i64, y: i64) -> [u8; 3] {
        let d = ((x * 31 + y * 17) % 3) as u8;
        image(l, x, y).map(|c| c.saturating_add(d))
    }

    /// Another picture of the same size.
    fn other_image(_: u32, x: i64, y: i64) -> [u8; 3] {
        [
            ((x * 3 + 128) % 256) as u8,
            ((y * 5 + 64) % 256) as u8,
            ((x + y) % 97 * 2) as u8,
        ]
    }

    fn fake(library: Library, levels: Vec<LevelInfo>, px: fn(u32, i64, i64) -> [u8; 3]) -> Fake {
        Fake {
            library,
            levels,
            px,
        }
    }

    /// Deep Zoom tiles of 512 px at downsample `dz` over the slide, as a scan plans them.
    fn plan(levels: &[LevelInfo], dz: f64) -> Vec<Region> {
        (0..2)
            .flat_map(|row| (0..2).map(move |col| (col, row)))
            .map(|(col, row)| dz_region(levels, dz, 512, col, row))
            .collect()
    }

    /// The strip TIFF without resolution, where fastslide lists its separate 500 x 300
    /// image as level 4 (downsample 12) and reads it for Deep Zoom downsample 16.
    #[test]
    fn another_image_listed_as_a_level_is_not_comparable() {
        let lamelle = fake(Library::Lamelle, strip_pyramid(), image);
        let mut with_extra = strip_pyramid();
        with_extra.push(level(500, 300, 12.0));
        let other = fake(Library::OpenSlide, with_extra, image);
        let why = check(
            &other,
            &lamelle,
            &plan(&other.levels, 16.0),
            &plan(&lamelle.levels, 16.0),
            SAMPLE,
        )
        .expect_err("not comparable");
        assert!(why.contains("L4 (500x300)"), "{why}");
        assert!(why.contains("L3 (750x500)"), "{why}");
        // at downsample 8 both read the 750 x 500 level: comparable
        let same = check(
            &other,
            &lamelle,
            &plan(&other.levels, 8.0),
            &plan(&lamelle.levels, 8.0),
            SAMPLE,
        )
        .unwrap();
        assert_eq!(same.worst_mean_diff, 0.0);
    }

    /// The same level sized differently by the two libraries (BIF's last levels): comparable
    /// when the reads are the same rectangles and the pixels match; another picture on it still
    /// fails, and so do reads that one library clips (its level covers less of the slide).
    #[test]
    fn the_same_level_sized_differently_is_compared_on_pixels() {
        let lamelle = fake(Library::Lamelle, strip_pyramid(), image);
        // level 2 (1500 px) 20 % narrower: downsample 4 reads 2 x 2 tiles of 512 px, all inside
        let mut narrower = strip_pyramid();
        narrower[2].width = 1200;
        let other = fake(Library::OpenSlide, narrower.clone(), image);
        let same = check(
            &other,
            &lamelle,
            &plan(&other.levels, 4.0),
            &plan(&lamelle.levels, 4.0),
            SAMPLE,
        )
        .unwrap();
        assert_eq!(same.worst_mean_diff, 0.0);
        let other = fake(Library::OpenSlide, narrower, other_image);
        check(
            &other,
            &lamelle,
            &plan(&other.levels, 4.0),
            &plan(&lamelle.levels, 4.0),
            SAMPLE,
        )
        .expect_err("another picture");
        // level 3 (750 px) a quarter narrower: the second column of tiles is clipped differently
        let mut clipped = strip_pyramid();
        clipped[3].width = 562;
        let other = fake(Library::OpenSlide, clipped, image);
        let why = check(
            &other,
            &lamelle,
            &plan(&other.levels, 8.0),
            &plan(&lamelle.levels, 8.0),
            SAMPLE,
        )
        .expect_err("a level covering less of the slide");
        assert!(why.contains("L3 (562x500)"), "{why}");
    }

    /// Two JPEG decoders of the same tiles: comparable, the differences reported.
    #[test]
    fn decoder_differences_pass() {
        let lamelle = fake(Library::Lamelle, strip_pyramid(), image);
        let other = fake(Library::OpenSlide, strip_pyramid(), image_other_decoder);
        let p = plan(&lamelle.levels, 4.0);
        let same = check(&other, &lamelle, &p, &p, SAMPLE).unwrap();
        assert_eq!(same.geometry_checked, 4);
        assert_eq!(same.pixels_checked, 4);
        assert!(same.worst_mean_diff > 0.5, "{same:?}");
        assert!(same.worst_mean_diff <= MAX_MEAN_DIFF, "{same:?}");
        assert_eq!(same.worst_max_diff, 2);
    }

    /// Same level sizes, another picture: the pixels fail it.
    #[test]
    fn another_picture_fails_on_pixels() {
        let lamelle = fake(Library::Lamelle, strip_pyramid(), image);
        let other = fake(Library::OpenSlide, strip_pyramid(), other_image);
        let p = plan(&lamelle.levels, 4.0);
        let why = check(&other, &lamelle, &p, &p, SAMPLE).expect_err("not comparable");
        assert!(why.contains("mean difference"), "{why}");
    }

    /// The same image placed a few pixels apart (as OpenSlide places BIF levels): comparable.
    #[test]
    fn a_few_pixels_apart_passes() {
        fn moved(l: u32, x: i64, y: i64) -> [u8; 3] {
            image(l, x + 5, y - 3)
        }
        let lamelle = fake(Library::Lamelle, strip_pyramid(), image);
        let other = fake(Library::OpenSlide, strip_pyramid(), moved);
        let p = plan(&lamelle.levels, 4.0);
        let same = check(&other, &lamelle, &p, &p, SAMPLE).unwrap();
        assert!(same.worst_mean_diff < 0.01, "{same:?}");
        assert!(same.worst_at.contains("shifted (-5, 3)"), "{same:?}");
    }

    /// Levels of the same size whose pixels are those of the next finer level (another level
    /// read in place of the one asked for): the pixels fail it.
    #[test]
    fn another_level_fails_on_pixels() {
        fn finer(l: u32, x: i64, y: i64) -> [u8; 3] {
            image(l, 2 * x, 2 * y)
        }
        let lamelle = fake(Library::Lamelle, strip_pyramid(), image);
        let other = fake(Library::OpenSlide, strip_pyramid(), finer);
        let p = plan(&lamelle.levels, 4.0);
        let why = check(&other, &lamelle, &p, &p, SAMPLE).expect_err("not comparable");
        assert!(why.contains("mean difference"), "{why}");
    }

    /// Blank reads (background) prove nothing: not comparable, whatever the other library
    /// reads.
    #[test]
    fn blank_reads_are_not_evidence() {
        fn blank(_: u32, _: i64, _: i64) -> [u8; 3] {
            [242, 242, 240]
        }
        let lamelle = fake(Library::Lamelle, strip_pyramid(), blank);
        let other = fake(Library::OpenSlide, strip_pyramid(), blank);
        let p = plan(&lamelle.levels, 4.0);
        let why = check(&other, &lamelle, &p, &p, SAMPLE).expect_err("no detail");
        assert!(why.contains("detail"), "{why}");
    }

    /// A scenario whose window is blank, on a level with detail elsewhere: the check reads a grid
    /// over the same level and finds it there (comparability is about the level). Another
    /// image there still fails.
    #[test]
    fn a_blank_window_falls_back_to_the_rest_of_the_level() {
        // level 2 (1500 x 1000) is blank left of x 1100, textured right of it
        fn patch(l: u32, x: i64, y: i64) -> [u8; 3] {
            if l == 2 && x >= 1100 {
                image(l, x, y)
            } else {
                [242, 242, 240]
            }
        }
        fn other_patch(l: u32, x: i64, y: i64) -> [u8; 3] {
            if l == 2 && x >= 1100 {
                other_image(l, x, y)
            } else {
                [242, 242, 240]
            }
        }
        let lamelle = fake(Library::Lamelle, strip_pyramid(), patch);
        let other = fake(Library::OpenSlide, strip_pyramid(), patch);
        // the plan's reads at downsample 4: level 2, x below 1024
        let p: Vec<Region> = plan(&lamelle.levels, 4.0)
            .into_iter()
            .filter(|r| r.x == 0)
            .collect();
        assert!(
            p.iter()
                .all(|r| r.level == 2 && r.x + i64::from(r.w) <= 1100)
        );
        let same = check(&other, &lamelle, &p, &p, SAMPLE).unwrap();
        assert_eq!(same.detailed, 1);
        assert!(same.pixels_checked > p.len(), "{same:?}");
        let different = fake(Library::OpenSlide, strip_pyramid(), other_patch);
        let why = check(&different, &lamelle, &p, &p, SAMPLE).expect_err("another image");
        assert!(why.contains("mean difference"), "{why}");
    }

    /// Reads too small to compare pixels on (under 32 x 32 px) fail, never pass.
    #[test]
    fn reads_too_small_fail() {
        let lamelle = fake(Library::Lamelle, strip_pyramid(), image);
        let other = fake(Library::OpenSlide, strip_pyramid(), image);
        let mut p = plan(&lamelle.levels, 4.0);
        p.iter_mut().for_each(|r| r.w = 20);
        let why = check(&other, &lamelle, &p, &p, SAMPLE).expect_err("too small");
        assert!(why.contains("32x32"), "{why}");
    }

    /// A level 1 % wider whose content drifts 60 px from lamelle's (as OpenSlide's BIF
    /// levels): the search widens by the difference of the sides, and it passes.
    #[test]
    fn a_drift_within_the_level_size_difference_passes() {
        fn drifted(l: u32, x: i64, y: i64) -> [u8; 3] {
            image(l, x - 60, y)
        }
        let lamelle = fake(Library::Lamelle, strip_pyramid(), image);
        let mut levels = strip_pyramid();
        levels[1] = level(3030, 2000, 2.0);
        let other = fake(Library::OpenSlide, levels, drifted);
        let p = plan(&lamelle.levels, 2.0);
        let same = check(&other, &lamelle, &p, &p, SAMPLE).unwrap();
        assert!(same.worst_mean_diff < 0.01, "{same:?}");
    }

    /// A read error, or nothing planned, is never comparable.
    #[test]
    fn errors_and_empty_plans_fail() {
        let lamelle = fake(Library::Lamelle, strip_pyramid(), image);
        let other = fake(Library::OpenSlide, strip_pyramid(), image);
        assert!(check(&other, &lamelle, &[], &[], SAMPLE).is_err());
        let mut p = plan(&lamelle.levels, 4.0);
        assert!(check(&other, &lamelle, &p[..1], &p, SAMPLE).is_err());
        p.iter_mut().for_each(|r| r.x = -1);
        let why = check(&other, &lamelle, &p, &p, SAMPLE).expect_err("read error");
        assert!(why.contains("read: outside"), "{why}");
    }
}
