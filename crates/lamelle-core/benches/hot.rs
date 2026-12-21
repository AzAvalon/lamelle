//! Micro-benchmarks of the hot paths.
//!
//! `plan` and the warm read are prepared in the crate: a slide owns blobs, and `Blob` is
//! crate-private. `claim` and `paint` are called directly. 16 and 64 threads on this machine
//! are more threads than cores; the run record says so.

use std::{
    hint::black_box,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use lamelle_core::core::{
    bench::{GridPlan, PlacedPlan, WarmRead},
    buf::PoolBuf,
    cache::{ChunkCache, Claimed},
    chunk::{Chunk, ChunkKey, ChunkKind, SlideId},
    exec::{Canvas, OutLayout, Paint as Blit, SampleView, Sink},
    geom::{Point, Size},
    pixel::{PixelFormat, SampleLayout, rgb8_to},
};

fn tune(group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>) {
    group.sample_size(10);
    group.measurement_time(Duration::from_millis(400));
    group.warm_up_time(Duration::from_millis(100));
}

/// Wall time for every thread to finish `iters` calls. Criterion divides by `iters`, so the
/// reported time is the per-call latency while the other threads do the same work.
fn wave(threads: usize, iters: u64, each: impl Fn() + Sync) -> Duration {
    let start = Instant::now();
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                for _ in 0..iters {
                    each();
                }
            });
        }
    });
    start.elapsed()
}

fn plan_grid(c: &mut Criterion) {
    let mut group = c.benchmark_group("plan_grid");
    tune(&mut group);
    for tiles in [1u32, 4, 16] {
        let chunks = u64::from(tiles) * u64::from(tiles);
        let plan = GridPlan::new(tiles);
        for threads in [1usize, 16, 64] {
            group.bench_with_input(
                BenchmarkId::new(format!("{chunks}chunks"), threads),
                &threads,
                |b, &threads| {
                    b.iter_custom(|iters| {
                        wave(threads, iters, || {
                            black_box(plan.once());
                        })
                    });
                },
            );
        }
    }
    group.finish();
}

fn plan_placed(c: &mut Criterion) {
    let mut group = c.benchmark_group("plan_placed");
    tune(&mut group);
    let plan = PlacedPlan::new();
    group.bench_function("10000", |b| b.iter(|| black_box(plan.once())));
    group.finish();
}

fn claim_hit(c: &mut Criterion) {
    let cache = ChunkCache::new(32 << 20);
    let key = ChunkKey {
        slide: SlideId(1),
        image: 0,
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index: 0,
    };
    let chunk = Chunk::U8 {
        size: Size { w: 16, h: 16 },
        layout: SampleLayout::RGB8,
        data: PoolBuf::detached(vec![1u8; 16 * 16 * 3]),
    };
    match cache.claim(key) {
        Claimed::Mine(claim) => {
            claim.publish(Ok(chunk)).expect("the seeded chunk is kept");
        }
        Claimed::Hit(_) | Claimed::Theirs(_) => panic!("seeding the cache did not claim it"),
    }
    let cache = Arc::new(cache);
    let mut group = c.benchmark_group("claim_hit");
    tune(&mut group);
    for threads in [1usize, 16, 64] {
        let cache = Arc::clone(&cache);
        group.bench_with_input(
            BenchmarkId::from_parameter(threads),
            &threads,
            |b, &threads| {
                b.iter_custom(|iters| {
                    wave(threads, iters, || {
                        let Claimed::Hit(hit) = cache.claim(key) else {
                            panic!("a seeded key missed");
                        };
                        black_box(hit.bytes());
                    })
                });
            },
        );
    }
    group.finish();
}

fn warm_read_512(c: &mut Criterion) {
    let mut group = c.benchmark_group("warm_read_512");
    tune(&mut group);
    let warm = WarmRead::new();
    let mut dst = vec![0u8; 512 * 512 * 3];
    group.bench_function("cached", |b| {
        b.iter(|| black_box(warm.read(&mut dst)));
    });
    group.finish();
}

fn paint_convert(c: &mut Criterion) {
    let mut group = c.benchmark_group("paint_convert");
    tune(&mut group);
    let src = vec![9u8; 512 * 512 * 3];
    for (name, format) in [
        ("Rgb8", PixelFormat::Rgb8),
        ("Rgba8", PixelFormat::Rgba8),
        ("Bgra8", PixelFormat::Bgra8),
    ] {
        let mut dst = vec![0u8; 512 * 512 * format.bytes_per_pixel()];
        group.bench_with_input(BenchmarkId::from_parameter(name), &format, |b, format| {
            b.iter(|| paint(&src, &mut dst, *format));
        });
    }
    group.finish();
}

/// `rgb8_to` alone on one 512-pixel row and on a 512 x 512 tile.
fn rgb8_to_loop(c: &mut Criterion) {
    let mut group = c.benchmark_group("rgb8_to");
    tune(&mut group);
    for (name, px) in [("row", 512usize), ("tile", 512 * 512)] {
        let src: Vec<u8> = (0..px * 3).map(|i| (i * 7) as u8).collect();
        for (fname, format) in [("Rgba8", PixelFormat::Rgba8), ("Bgra8", PixelFormat::Bgra8)] {
            let mut dst = vec![0u8; px * 4];
            group.bench_function(format!("{name}/{fname}"), |b| {
                b.iter(|| black_box(rgb8_to(format, black_box(&src), &mut dst)));
            });
        }
    }
    group.finish();
}

fn paint(src: &[u8], dst: &mut [u8], format: PixelFormat) {
    let mut sink = Window { format, data: dst };
    let mut canvas = Canvas::on_sink(Point::default(), &mut sink, false);
    canvas
        .paint(Blit {
            at: Point::default(),
            size: Size { w: 512, h: 512 },
            view: SampleView {
                layout: SampleLayout::RGB8,
                stride: 512 * 3,
                offset: 0,
                data: src,
            },
        })
        .expect("RGB8 paints into this format");
    black_box(sink.data[0]);
}

struct Window<'a> {
    format: PixelFormat,
    data: &'a mut [u8],
}

impl Sink for Window<'_> {
    fn layout(&self) -> OutLayout {
        OutLayout::new(self.format, 512, 512, 512 * self.format.bytes_per_pixel())
    }
    fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
        let stride = 512 * self.format.bytes_per_pixel();
        let start = usize::try_from(y).unwrap_or(0) * stride;
        let len = usize::try_from(n).unwrap_or(0) * stride;
        &mut self.data[start..start + len]
    }
}

criterion_group!(
    hot,
    plan_grid,
    plan_placed,
    claim_hit,
    warm_read_512,
    paint_convert,
    rgb8_to_loop
);
criterion_main!(hot);
