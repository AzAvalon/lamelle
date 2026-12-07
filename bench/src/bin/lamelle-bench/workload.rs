//! What a benchmark reads, in Deep Zoom tiles of the slide's level-0 geometry, the same for every
//! library: product-like scans, viewer sessions, random reads, several slides at once. Each
//! library then reads every tile from its own levels by the same rule
//! ([`lamelle_bench::dz_region`]).
//!
//! The viewer and random reads emulate the users of a tile server's viewer: tissue is found on
//! a low-resolution level, users zoom onto tissue points and pan, random tiles land on tissue.

use std::path::Path;

use lamelle_bench::{
    Backend, LevelInfo, Region, Scan, dz_downsample, dz_region, level_for, scan_tiles,
};
use serde::{Deserialize, Serialize};

/// Viewport of the viewer sessions (a full-HD screen).
const VIEW_W: f64 = 1920.0;
const VIEW_H: f64 = 1080.0;

/// What the workloads need to know about a slide, measured once: level-0 size, resolution,
/// and where the tissue is.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub width: u64,
    pub height: u64,
    pub mpp: Option<f64>,
    /// Level-0 boxes (x, y, w, h) of the cells with tissue.
    pub tissue: Vec<[f64; 4]>,
}

impl Profile {
    /// Measures `slide`: its low-resolution level closest to 1024 px wide is cut into cells 32 to
    /// a row; a cell has tissue when its luma varies more than in 60 % of the cells (texture is
    /// what makes tissue tiles compress to more bytes than blank ones; brightness would miss
    /// fluorescence slides).
    pub fn measure(name: &str, slide: &dyn Backend) -> Result<Profile, String> {
        let levels = slide.levels();
        let lv = (0..levels.len())
            .min_by_key(|&l| (levels[l].width as i64 - 1024).abs())
            .ok_or("no level")?;
        let l = levels[lv];
        let whole = Region {
            level: lv as u32,
            x0: 0,
            y0: 0,
            x: 0,
            y: 0,
            w: l.width as u32,
            h: l.height as u32,
            dz: None,
        };
        let data =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| slide.read_rgb(&whole)))
                .map_err(|_| format!("tissue level {lv}: the read failed"))?;
        if data.len() as u64 != l.width * l.height * 3 {
            return Err(format!("tissue level {lv}: {} bytes", data.len()));
        }
        let cell = (l.width / 32).max(1);
        let (cols, rows) = (l.width.div_ceil(cell), l.height.div_ceil(cell));
        let mut cells = Vec::new();
        for r in 0..rows {
            for c in 0..cols {
                let (mut sum, mut sq, mut n) = (0f64, 0f64, 0f64);
                for y in r * cell..((r + 1) * cell).min(l.height) {
                    let row = &data[(y * l.width * 3) as usize..((y + 1) * l.width * 3) as usize];
                    for x in c * cell..((c + 1) * cell).min(l.width) {
                        let p = &row[(x * 3) as usize..(x * 3 + 3) as usize];
                        let luma = 0.299 * f64::from(p[0])
                            + 0.587 * f64::from(p[1])
                            + 0.114 * f64::from(p[2]);
                        sum += luma;
                        sq += luma * luma;
                        n += 1.0;
                    }
                }
                let var = (sq / n - (sum / n).powi(2)).max(0.0);
                cells.push((var, c, r));
            }
        }
        let mut vars: Vec<f64> = cells.iter().map(|c| c.0).collect();
        vars.sort_by(f64::total_cmp);
        let cut = vars[(vars.len() * 6 / 10).min(vars.len() - 1)];
        let mut tissue: Vec<_> = cells.iter().filter(|c| c.0 > cut).collect();
        if tissue.is_empty() {
            tissue = cells.iter().collect();
        }
        let s = cell as f64 * l.downsample;
        Ok(Profile {
            name: name.to_string(),
            width: levels[0].width,
            height: levels[0].height,
            mpp: slide.mpp(),
            tissue: tissue
                .into_iter()
                .map(|&(_, c, r)| [c as f64 * s, r as f64 * s, s, s])
                .collect(),
        })
    }

    pub fn load(path: &Path) -> Option<Profile> {
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_string(self).expect("profile JSON"))
    }

    /// Size of Deep Zoom level `e` (downsample 2^e).
    fn dims(&self, e: u32) -> (i64, i64) {
        let d = (1u64 << e) as f64;
        (
            (self.width as f64 / d).ceil() as i64,
            (self.height as f64 / d).ceil() as i64,
        )
    }

    /// The coarsest Deep Zoom level (1 x 1 px).
    fn coarsest(&self) -> u32 {
        (self.width.max(self.height) as f64).log2().ceil() as u32
    }

    /// A random level-0 point on tissue.
    fn on_tissue(&self, rng: &mut Rng) -> (f64, f64) {
        let [x, y, w, h] = self.tissue[rng.below(self.tissue.len() as u64) as usize];
        (
            (x + rng.unit() * w).min(self.width as f64 - 1.0),
            (y + rng.unit() * h).min(self.height as f64 - 1.0),
        )
    }
}

/// One Deep Zoom tile of one of the slides of a workload.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tile {
    pub slide: usize,
    /// Downsample (a power of two).
    pub dz: f64,
    pub col: i64,
    pub row: i64,
}

/// Users, each reading views one after the other (a view: tiles read together, `inflight` at a
/// time per user).
#[derive(Clone, Debug)]
pub struct Workload {
    pub tile: u32,
    pub inflight: usize,
    pub sessions: Vec<Vec<Vec<Tile>>>,
    /// A level scan ([`Workload::level_scan`]): its regions depend on the slide's levels, so
    /// they are made by [`Workload::regions`] and `sessions` holds one empty view.
    pub level_scan: Option<LevelScan>,
}

/// The windows of a level in row-major order, as lamelle's `scan` walks it: the level a
/// Deep Zoom tile of downsample `dz` is read from, in windows of the side that tile has there,
/// the first `tiles` of them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LevelScan {
    pub dz: f64,
    pub tiles: usize,
}

impl Workload {
    #[cfg(test)]
    pub fn tiles(&self) -> impl Iterator<Item = &Tile> {
        self.sessions.iter().flatten().flatten()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.tiles().count()
    }

    /// The reads of a library: every tile as a region of the slide's levels (`levels[slide]`).
    pub fn regions(&self, levels: &[Vec<LevelInfo>]) -> Vec<Vec<Vec<(usize, Region)>>> {
        if let Some(ls) = self.level_scan {
            return vec![vec![level_windows(&levels[0], ls, self.tile)]];
        }
        self.sessions
            .iter()
            .map(|s| {
                s.iter()
                    .map(|v| {
                        v.iter()
                            .map(|t| {
                                let r = dz_region(&levels[t.slide], t.dz, self.tile, t.col, t.row);
                                (t.slide, r)
                            })
                            .collect()
                    })
                    .collect()
            })
            .collect()
    }

    /// A scan of `scan` (one view, `threads` reads in flight): see [`lamelle_bench::plan`].
    pub fn scan(p: &Profile, scan: Scan, centre: Option<(f64, f64)>, threads: usize) -> Workload {
        let dz = dz_downsample(p.mpp, scan.mpp);
        let tiles = scan_tiles(p.width as f64, p.height as f64, dz, scan, centre)
            .into_iter()
            .map(|(col, row)| Tile {
                slide: 0,
                dz,
                col,
                row,
            })
            .collect();
        Workload {
            tile: scan.tile,
            inflight: threads,
            sessions: vec![vec![tiles]],
            level_scan: None,
        }
    }

    /// The first `tiles` windows of a row-major scan of the level read for `tile` px Deep Zoom
    /// tiles at about `mpp` (`threads` reads in flight): see [`LevelScan`].
    pub fn level_scan(p: &Profile, tile: u32, mpp: f64, tiles: usize, threads: usize) -> Workload {
        Workload {
            tile,
            inflight: threads,
            sessions: vec![vec![Vec::new()]],
            level_scan: Some(LevelScan {
                dz: dz_downsample(p.mpp, mpp),
                tiles,
            }),
        }
    }

    /// `users` viewer sessions of `tile` px tiles, `inflight` requests in flight each. A session
    /// fits the slide to the viewport, then for each of `points` tissue points zooms in level by
    /// level onto it (down to one of the 4 finest levels), pans 10 steps of a third of the
    /// viewport, zooms out 2 levels and pans 3 steps. Like a browser, a session never reads a
    /// tile twice.
    pub fn viewer(
        p: &Profile,
        tile: u32,
        users: usize,
        inflight: usize,
        points: usize,
        seed: u64,
    ) -> Workload {
        let t = f64::from(tile);
        let (w0, h0) = (p.width as f64, p.height as f64);
        // the finest level that fits the viewport
        let fit = (0..=p.coarsest())
            .find(|&e| {
                let (w, h) = p.dims(e);
                w as f64 <= VIEW_W && h as f64 <= VIEW_H
            })
            .unwrap_or(p.coarsest());
        let view = |e: u32, cx: f64, cy: f64| -> Vec<(u32, i64, i64)> {
            let (w, h) = p.dims(e);
            let d = (1u64 << e) as f64;
            let (x0, y0) = (cx / d - VIEW_W / 2.0, cy / d - VIEW_H / 2.0);
            let (c0, r0) = (
                (x0 / t).floor().max(0.0) as i64,
                (y0 / t).floor().max(0.0) as i64,
            );
            let c1 = ((w - 1) / i64::from(tile)).min(((x0 + VIEW_W) / t).floor() as i64);
            let r1 = ((h - 1) / i64::from(tile)).min(((y0 + VIEW_H) / t).floor() as i64);
            (r0..=r1)
                .flat_map(|r| (c0..=c1).map(move |c| (e, c, r)))
                .collect()
        };
        let sessions = (0..users)
            .map(|u| {
                let mut rng = Rng(seed * 100 + u as u64);
                let (mut cx, mut cy) = (w0 / 2.0, h0 / 2.0);
                let mut views = vec![(fit, cx, cy)];
                let pan = |rng: &mut Rng| {
                    [
                        (1.0, 0.0),
                        (-1.0, 0.0),
                        (0.0, 1.0),
                        (0.0, -1.0),
                        (1.0, 1.0),
                        (-1.0, 1.0),
                    ][rng.below(6) as usize]
                };
                for _ in 0..points {
                    (cx, cy) = p.on_tissue(&mut rng);
                    let target = (rng.below(4) as u32).min(fit);
                    for e in (target..fit).rev() {
                        views.push((e, cx, cy));
                    }
                    let mut e = target;
                    let (dx, dy) = pan(&mut rng);
                    for steps in [10, 3] {
                        let step = VIEW_W / 3.0 * (1u64 << e) as f64;
                        for _ in 0..steps {
                            cx = (cx + dx * step).clamp(0.0, w0);
                            cy = (cy + dy * step * VIEW_H / VIEW_W).clamp(0.0, h0);
                            views.push((e, cx, cy));
                        }
                        e = (e + 2).min(fit);
                    }
                }
                let mut seen = std::collections::HashSet::new();
                views
                    .into_iter()
                    .map(|(e, x, y)| {
                        view(e, x, y)
                            .into_iter()
                            .filter(|t| seen.insert(*t))
                            .map(|(e, col, row)| Tile {
                                slide: 0,
                                dz: (1u64 << e) as f64,
                                col,
                                row,
                            })
                            .collect::<Vec<_>>()
                    })
                    .filter(|v| !v.is_empty())
                    .collect()
            })
            .collect();
        Workload {
            tile,
            inflight,
            sessions,
            level_scan: None,
        }
    }

    /// `n` single tiles of `tile` px at random levels among the 8 finest and random tissue
    /// positions, spread over `profiles` in turn (several slides open at once), `inflight` in
    /// flight.
    pub fn random(
        profiles: &[Profile],
        tile: u32,
        n: usize,
        inflight: usize,
        seed: u64,
    ) -> Workload {
        let mut rng = Rng(seed);
        let tiles = (0..n)
            .map(|i| {
                let slide = i % profiles.len();
                let p = &profiles[slide];
                let e = rng.below(u64::from((p.coarsest() + 1).min(8))) as u32;
                let (x, y) = p.on_tissue(&mut rng);
                let (w, h) = p.dims(e);
                let d = (1u64 << e) as f64;
                Tile {
                    slide,
                    dz: d,
                    col: ((x / d) as i64 / i64::from(tile)).min((w - 1) / i64::from(tile)),
                    row: ((y / d) as i64 / i64::from(tile)).min((h - 1) / i64::from(tile)),
                }
            })
            .collect();
        Workload {
            tile,
            inflight,
            sessions: vec![vec![tiles]],
            level_scan: None,
        }
    }
}

/// The windows of `ls` on a slide of these levels: level [`level_for`] of its downsample, in
/// windows of the side a `tile` px Deep Zoom tile has there (rounded up), clipped to the
/// level, row by row.
fn level_windows(levels: &[LevelInfo], ls: LevelScan, tile: u32) -> Vec<(usize, Region)> {
    let level = level_for(levels, ls.dz);
    let l = levels[level];
    let side = ((f64::from(tile) * ls.dz / l.downsample).ceil() as u64).max(1);
    let cols = l.width.div_ceil(side);
    let rows = l.height.div_ceil(side);
    (0..rows)
        .flat_map(|r| (0..cols).map(move |c| (c, r)))
        .take(ls.tiles)
        .map(|(c, r)| {
            let (x, y) = (c * side, r * side);
            (
                0,
                Region {
                    level: level as u32,
                    x0: (x as f64 * l.downsample) as i64,
                    y0: (y as f64 * l.downsample) as i64,
                    x: x as i64,
                    y: y as i64,
                    w: side.min(l.width - x) as u32,
                    h: side.min(l.height - y) as u32,
                    dz: None,
                },
            )
        })
        .collect()
}

/// splitmix64: reproducible workloads without a dependency.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// FNV-1a over 8-byte words: digests of reads and of plans.
pub fn fnv(b: &[u8]) -> u64 {
    let (words, rest) = b.as_chunks::<8>();
    let h = words.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, w| {
        (h ^ u64::from_le_bytes(*w)).wrapping_mul(0x100_0000_01b3)
    });
    rest.iter()
        .fold(h, |h, &v| (h ^ u64::from(v)).wrapping_mul(0x100_0000_01b3))
}

/// Digest of the regions a library reads: equal digests, same reads.
pub fn plan_digest(reads: &[Vec<Vec<(usize, Region)>>]) -> String {
    let mut bytes = Vec::new();
    for (s, r) in reads.iter().flatten().flatten() {
        for v in [
            *s as i64,
            i64::from(r.level),
            r.x,
            r.y,
            i64::from(r.w),
            i64::from(r.h),
        ] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    format!("{:016x}", fnv(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> Profile {
        Profile {
            name: "t".into(),
            width: 100_000,
            height: 80_000,
            mpp: Some(0.25),
            tissue: vec![
                [40_000.0, 30_000.0, 3_000.0, 3_000.0],
                [10_000.0, 60_000.0, 3_000.0, 3_000.0],
            ],
        }
    }

    #[test]
    fn viewer_sessions_are_reproducible_and_never_repeat_a_tile() {
        let p = profile();
        let a = Workload::viewer(&p, 512, 8, 6, 6, 1);
        let b = Workload::viewer(&p, 512, 8, 6, 6, 1);
        assert_eq!(a.sessions, b.sessions);
        assert_eq!(a.sessions.len(), 8);
        for s in &a.sessions {
            let all: Vec<_> = s
                .iter()
                .flatten()
                .map(|t| (t.dz as u64, t.col, t.row))
                .collect();
            let set: std::collections::HashSet<_> = all.iter().collect();
            assert_eq!(set.len(), all.len());
            // the first view fits the slide to the viewport: 100,000 x 80,000 px / 128
            assert_eq!(s[0][0].dz, 128.0);
        }
    }

    #[test]
    fn random_tiles_stay_in_the_finest_8_levels_and_on_the_slide() {
        let p = profile();
        let w = Workload::random(&[p.clone(), p], 512, 2000, 16, 7);
        assert_eq!(w.len(), 2000);
        for t in w.tiles() {
            assert!(t.dz <= 128.0);
            assert!(t.col * 512 * (t.dz as i64) < 100_000 && t.row * 512 * (t.dz as i64) < 80_000);
        }
        assert!(w.tiles().any(|t| t.slide == 1));
    }

    #[test]
    fn a_level_scan_walks_the_level_row_by_row() {
        let p = profile();
        let levels = vec![vec![
            LevelInfo {
                width: 100_000,
                height: 80_000,
                downsample: 1.0,
            },
            LevelInfo {
                width: 25_000,
                height: 20_000,
                downsample: 4.0001,
            },
        ]];
        // 0.25 mpp at level 0: 1.0 mpp is downsample 4, level 1, windows of 512 px
        let w = Workload::level_scan(&p, 512, 1.0, 60, 2);
        let r = &w.regions(&levels)[0][0];
        assert_eq!(r.len(), 60);
        let cols = 25_000u64.div_ceil(512) as usize;
        assert_eq!((r[0].1.level, r[0].1.x, r[0].1.y), (1, 0, 0));
        assert_eq!((r[1].1.x, r[cols].1.x, r[cols].1.y), (512, 0, 512));
        // the last column is clipped to the level
        assert_eq!(r[cols - 1].1.w, 25_000 - 512 * (cols as u32 - 1));
        assert!(
            r.iter()
                .all(|(s, r)| *s == 0 && r.dz.is_none() && r.h == 512)
        );
        // a level of fewer windows than asked: all of them
        let all = Workload::level_scan(&p, 512, 1.0, 1_000_000, 1).regions(&levels)[0][0].len();
        assert_eq!(all, cols * 20_000usize.div_ceil(512));
    }

    #[test]
    fn scan_matches_plan() {
        let p = profile();
        let s = Scan {
            tile: 224,
            mpp: 0.5,
            window: 8,
        };
        let levels = vec![vec![LevelInfo {
            width: 100_000,
            height: 80_000,
            downsample: 1.0,
        }]];
        let w = Workload::scan(&p, s, None, 4);
        let ours: Vec<Region> = w.regions(&levels)[0][0].iter().map(|r| r.1).collect();
        assert_eq!(ours, lamelle_bench::plan(&levels[0], p.mpp, s, None));
    }
}
