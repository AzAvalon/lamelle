//! Native stream planning against cold, in-memory tiled TIFFs.

use std::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

use bytes::Bytes;

use super::*;
use crate::{
    Image, ReadRequest, Result, StreamOptions,
    core::{
        io::{Access, Advice, BoxFut},
        source::CacheClass,
        test_rng::Rng,
    },
};

// Model one physical GET per range, not per call to the vectorized Blob API.
struct Meter {
    advised: AtomicU64,
    data: MemBlob,
    metadata: AtomicU64,
    gets: AtomicU64,
    bytes: AtomicU64,
}

impl Blob for Meter {
    fn advise(&self, advice: Advice) {
        if let Advice::WillNeed(ranges) = advice {
            self.advised.fetch_add(ranges.len() as u64, Relaxed);
        }
    }

    fn len(&self) -> u64 {
        self.data.len()
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            let parts = self.data.get(ranges, why).await?;
            if why == Access::Metadata {
                self.metadata.fetch_add(parts.len() as u64, Relaxed);
            } else {
                self.gets.fetch_add(parts.len() as u64, Relaxed);
                self.bytes
                    .fetch_add(parts.iter().map(|p| p.len() as u64).sum(), Relaxed);
            }
            Ok(parts)
        })
    }
}

fn cold(bytes: Bytes) -> (Slide, Arc<Meter>) {
    let meter = Arc::new(Meter {
        advised: AtomicU64::default(),
        data: MemBlob::new(bytes),
        metadata: AtomicU64::default(),
        gets: AtomicU64::default(),
        bytes: AtomicU64::default(),
    });
    let engine = Engine::builder().threads(2).tile_cache(0).build().unwrap();
    let slide = engine.open(Location::Blob(meter.clone())).unwrap();
    (slide, meter)
}

fn tiled(side: u16, across: u32, down: u32) -> Bytes {
    let s = u32::from(side);
    let len = s * s * 3;
    let n = across * down;
    let mut dir = testutil::tiled_rgb(s * across, s * down, side, side, vec![len; n as usize]);
    // Reverse physical order so adjacency never implies increasing offsets.
    let offsets = dir.iter_mut().find(|e| e.0 == tag::TILE_OFFSETS).unwrap();
    offsets.1 = V::At((0..n).rev().map(|i| i * len).collect());
    let data: Vec<_> = (0..n)
        .flat_map(|t| (0..len).map(move |i| sample(t, i)))
        .collect();
    testutil::build(&[dir], &data).0.into()
}

fn visit(
    slide: &Slide,
    requests: &[ReadRequest],
    options: StreamOptions,
    ordered: bool,
    mut consume: impl FnMut(usize, Result<Image>),
) {
    let input = requests.iter().copied();
    if ordered {
        for (i, result) in slide
            .read_stream_with(input, options)
            .blocking()
            .enumerate()
        {
            consume(i, result);
        }
    } else {
        for (i, result) in slide.read_stream_unordered_with(input, options).blocking() {
            consume(i, result);
        }
    }
}

fn compare(bytes: Bytes, requests: &[ReadRequest], options: StreamOptions, seed: u64) {
    let (reference, _) = cold(bytes.clone());
    let outcome = |r: Result<Image>| r.map_err(|e| (e.kind(), e.to_string()));
    let expected: Vec<_> = requests
        .iter()
        .map(|&r| outcome(reference.read(r)))
        .collect();
    for ordered in [true, false] {
        let (slide, _) = cold(bytes.clone());
        let context = format!("seed={seed} ordered={ordered} {options:?} trace={requests:?}");
        let mut seen = vec![false; requests.len()];
        visit(&slide, requests, options, ordered, |i, result| {
            assert!(i < seen.len() && !seen[i], "{context} index={i}");
            seen[i] = true;
            assert_eq!(outcome(result), expected[i], "{context} index={i}");
        });
        assert!(seen.into_iter().all(|v| v), "{context}");
        assert_eq!(
            slide.engine().core().cache(CacheClass::Chunks).claimed(),
            0,
            "{context}"
        );
    }
}

#[test]
fn shuffled_quadrants_share_one_cold_fetch_and_decode() {
    let bytes = tiled(512, 1, 1);
    let requests = [(256, 0), (0, 256), (0, 0), (256, 256)]
        .map(|(x, y)| ReadRequest::level(0, x, y, 256, 256));
    let (reference, _) = cold(bytes.clone());
    let expected = requests.map(|r| reference.read(r).unwrap());
    for ordered in [true, false] {
        let (slide, meter) = cold(bytes.clone());
        let mut seen = [false; 4];
        visit(
            &slide,
            &requests,
            StreamOptions::new(4, 1 << 20),
            ordered,
            |i, result| {
                assert!(!std::mem::replace(&mut seen[i], true));
                assert_eq!(result.unwrap(), expected[i]);
            },
        );
        assert!(seen.into_iter().all(|v| v));
        assert_eq!(meter.gets.load(Relaxed), 1);
        assert_eq!(meter.bytes.load(Relaxed), 512 * 512 * 3);
        let stats = slide.engine().stats();
        // Native RGB reads have no compose jobs in the pool histogram.
        assert_eq!(stats.pool.decode.count(), 1);
        assert_eq!(stats.tiles.entries, 0);
        assert_eq!(stats.pixel_bytes, 0);
        assert_eq!(slide.engine().core().cache(CacheClass::Chunks).claimed(), 0);
    }
}

#[test]
fn cold_advice_is_deduplicated_and_warm_reads_skip_it() {
    // One TIFF tile stores its offset and length inline, so resolving the
    // descriptor needs no cold offset-table read.
    let (_, meter) = cold(tiled(128, 1, 1));
    let slide = engine().open(Location::Blob(meter.clone())).unwrap();
    let r = ReadRequest::level(0, 0, 0, 32, 32);
    meter.advised.store(0, Relaxed);
    for _ in 0..2 {
        visit(
            &slide,
            &[r, r],
            StreamOptions::default(),
            true,
            |_, result| {
                result.unwrap();
            },
        );
        assert_eq!(meter.advised.load(Relaxed), 1);
        assert_eq!(meter.gets.load(Relaxed), 1);
    }
}

#[test]
fn large_input_plans_only_a_bounded_prefix() {
    let (slide, _) = cold(tiled(32, 2, 2));
    let mut rng = Rng::new(17);
    let pulled = std::cell::Cell::new(0);
    let input = (0..100_000).map(|_| {
        pulled.set(pulled.get() + 1);
        ReadRequest::level(0, rng.range_i64(0, 48), rng.range_i64(0, 48), 16, 16)
    });
    let mut stream = slide
        .read_stream_with(input, StreamOptions::default())
        .blocking();
    stream.next().unwrap().unwrap();
    assert_eq!(pulled.get(), 8);
}

#[test]
fn seeded_windows_match_single_reads_across_refills() {
    for seed in 1..=12 {
        let mut rng = Rng::new(seed);
        let bytes = match seed % 3 {
            0 => tiled(16, 3, 2),
            1 => slide_bytes(true).into(),
            _ => packed_slide_bytes().into(),
        };
        let mut trace = vec![];
        for _ in 0..32 {
            let x = rng.range_i64(-8, 48);
            let y = rng.range_i64(-8, 32);
            let w = rng.pick(&[4, 8, 16, 24]);
            let h = rng.pick(&[4, 8, 16]);
            let r = ReadRequest::level(0, x, y, w, h);
            trace.push(match rng.below(8) {
                0 => r.format(PixelFormat::Rgba8),
                1 => r.reduce(1),
                2 if !trace.is_empty() => rng.pick(&trace),
                _ => r,
            });
        }
        let options = StreamOptions::new(rng.pick(&[2, 4, 8]), rng.pick(&[512, 2048, 8192]));
        compare(bytes, &trace, options, seed);
    }
}

#[test]
fn shared_truncated_tile_and_invalid_requests_do_not_poison_other_reads() {
    let mut bytes = packed_slide_bytes();
    bytes.pop();
    let bytes = Bytes::from(bytes);
    let good = ReadRequest::level(0, 0, 0, 4, 4);
    let bad = ReadRequest::level(0, 32, 16, 4, 4);
    let (reference, _) = cold(bytes.clone());
    assert!(reference.read(bad).is_err());
    assert!(reference.read(good).is_ok());
    let trace = [
        good,
        bad,
        bad.format(PixelFormat::Rgba8),
        good.image(9),
        ReadRequest::level(7, 0, 0, 4, 4),
        good,
    ];
    compare(bytes, &trace, StreamOptions::default(), 0);
}

// taskset -c 4 cargo test --release -p lamelle-core synthetic_traces -- --ignored --nocapture
#[test]
#[ignore = "local synthetic timing comparison"]
fn synthetic_traces() {
    let bytes = tiled(128, 8, 8);
    let mut rng = Rng::new(7);
    let aligned: Vec<_> = (0..64)
        .map(|i| ReadRequest::level(0, i % 8 * 128, i / 8 * 128, 128, 128))
        .collect();
    let scattered: Vec<_> = (0..64)
        .map(|_| {
            ReadRequest::level(
                0,
                rng.range_i64(0, 7) * 128,
                rng.range_i64(0, 7) * 128,
                64,
                64,
            )
        })
        .collect();
    let overlapping: Vec<_> = (0..64)
        .map(|i| ReadRequest::level(0, i % 4 * 128 + (i / 4 % 4) * 8, i / 16 * 128, 64, 64))
        .collect();
    for (name, trace) in [
        ("aligned", aligned),
        ("scattered", scattered),
        ("overlapping", overlapping),
    ] {
        for ordered in [true, false] {
            for planned in [false, true] {
                let (slide, meter) = cold(bytes.clone());
                let options = StreamOptions::default();
                let options = if planned { options } else { options.baseline() };
                let mut first = None;
                let mut count = 0;
                let start = Instant::now();
                visit(&slide, &trace, options, ordered, |_, result| {
                    first.get_or_insert_with(|| start.elapsed());
                    std::hint::black_box(result.unwrap());
                    count += 1;
                });
                let elapsed = start.elapsed();
                assert_eq!(count, trace.len());
                let stats = slide.engine().stats();
                let decodes = stats.pool.decode.count();
                // Each request touches exactly one native tile.
                eprintln!(
                    "{name} ordered={ordered} planned={planned} reads/s={:.0} first_us={} \
                     decodes={decodes} reuse={} bytes={} GETs={} metadata_GETs={} peak_pixel_bytes={}",
                    count as f64 / elapsed.as_secs_f64(),
                    first.unwrap().as_micros(),
                    count as u64 - decodes,
                    meter.bytes.load(Relaxed),
                    meter.gets.load(Relaxed),
                    meter.metadata.load(Relaxed),
                    stats.peak_pixel_bytes,
                );
            }
        }
    }
}
