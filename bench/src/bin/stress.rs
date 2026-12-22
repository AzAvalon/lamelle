//! stress <slide> [regions] [threads] [cache_mib]: random regions on random levels read once single-threaded
//! from an empty cache, then concurrently from many threads with a small shared cache (constant
//! evictions, concurrent misses on the same tiles). Every concurrent read must match.
//! `cache_mib` is the tile cache (24 MiB by default).
//!
//! ```text
//! cargo run --release -p lamelle-bench --bin stress -- CMU-1.svs 300 16 24
//! ```
use std::sync::atomic::{AtomicUsize, Ordering};

use lamelle::{Engine, ReadRequest};

fn hash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf29ce484222325u64, |h, &v| {
        (h ^ u64::from(v)).wrapping_mul(0x100000001b3)
    })
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let n: usize = a.get(2).map_or(300, |v| v.parse().unwrap());
    let threads: usize = a.get(3).map_or(16, |v| v.parse().unwrap());
    let cache: u64 = a.get(4).map_or(24, |v| v.parse().unwrap());
    let engine = Engine::builder().tile_cache(cache << 20).build().unwrap();
    let slide = engine.open(a[1].as_str()).unwrap();
    let mut seed = 0x9e3779b97f4a7c15u64;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    // regions clustered so that reads share tiles
    let levels = slide.levels().to_vec();
    let mut regions = Vec::new();
    for _ in 0..n {
        let l = (rnd() % levels.len().min(5) as u64) as usize;
        let lv = levels[l];
        let (w, h) = (64 + (rnd() % 700) as u32, 64 + (rnd() % 700) as u32);
        let cx = lv.width as i64 / 2 + (rnd() % 4000) as i64 - 2000;
        let cy = lv.height as i64 / 2 + (rnd() % 4000) as i64 - 2000;
        regions.push((l, cx.max(-100), cy.max(-100), w, h));
    }
    // reference: one thread, every read starting from an empty cache
    let t = std::time::Instant::now();
    let want: Vec<u64> = regions
        .iter()
        .map(|&(l, x, y, w, h)| {
            engine.clear();
            hash(
                slide
                    .read(ReadRequest::at_level(l, x, y, w, h))
                    .unwrap()
                    .as_bytes(),
            )
        })
        .collect();
    let serial = t.elapsed();
    engine.clear();
    let next = AtomicUsize::new(0);
    let bad = AtomicUsize::new(0);
    let t = std::time::Instant::now();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= 3 * n {
                        break;
                    }
                    // each region three times, interleaved
                    let k = (i * 7919) % n;
                    let (l, x, y, w, h) = regions[k];
                    if hash(
                        slide
                            .read(ReadRequest::at_level(l, x, y, w, h))
                            .unwrap()
                            .as_bytes(),
                    ) != want[k]
                    {
                        bad.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    println!(
        "{}: {} regions x3 on {threads} threads: {} mismatches (serial uncached {:.2}s, concurrent {:.2}s)",
        slide.info().flavor,
        n,
        bad.load(Ordering::Relaxed),
        serial.as_secs_f64(),
        t.elapsed().as_secs_f64()
    );
    assert_eq!(bad.load(Ordering::Relaxed), 0);
}
