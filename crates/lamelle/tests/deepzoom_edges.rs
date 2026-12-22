//! Deep Zoom edge cases (feature `deepzoom`): overlaps larger than the tiles, tiles larger than
//! the slide, a 1 x 1 slide, the last row and column, out-of-range tiles, tiles past the read
//! limit, concurrent readers of composed levels, and a store failing under them. Each test
//! reads through an engine whose reads may take 4 MiB.

use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use lamelle_core::{
    Backend, BoxFut, ByteSize, Bytes, Engine, Entry, Error, ErrorKind, Image, Limit, Limits,
    Location, ObjectMeta, Opened, Slide, StorageClass, StorageError, StoreOptions, Version,
    core::{error::InvalidRequest, task::block_on},
    deepzoom::{DeepZoom, DeepZoomOptions},
};
use lamelle_testkit::slides::{TempDir, pixel, tiff_bytes, tiled_tiff, write_tiff};
use rstest::{fixture, rstest};

/// Bytes a read or tile may take (4 MiB).
const MAX_REGION: u64 = 4 << 20;

/// FNV-1a of the bytes: equal pixels, equal hashes.
fn hash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &v| {
        (h ^ u64::from(v)).wrapping_mul(0x100_0000_01b3)
    })
}

/// The default limits, reads within [`MAX_REGION`].
fn limits() -> Limits {
    let mut l = Limits::default();
    l.read_bytes = ByteSize::bytes(MAX_REGION);
    l
}

/// An engine whose reads take at most [`MAX_REGION`] bytes, without hedged requests.
#[fixture]
fn engine() -> Engine {
    Engine::builder()
        .limits(limits())
        .store(StoreOptions::default().hedge(false))
        .build()
        .unwrap()
}

/// A `w` x `h` slide of 16 px tiles (pixel (x, y) = (x, y, x^y)), kept for the test.
fn slide(engine: &Engine, w: u32, h: u32) -> (Slide, TempDir) {
    let (p, d) = write_tiff("dz-edges", w, h, 16);
    (engine.open(&p).unwrap(), d)
}

/// `got` is the read limit refusing `width` x `height` RGB pixels.
fn refused(got: &lamelle_core::Result<Image>, width: u64, height: u64) {
    match got {
        Err(Error::LimitExceeded { value, max, .. }) => {
            assert_eq!((*value, *max), (width * height * 3, MAX_REGION));
        }
        other => panic!("{:?}", other.as_ref().map(|t| (t.width(), t.height()))),
    }
}

/// Every pixel of `img` is the slide's at (`x`, `y`) + its position.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "offsets in a small test image"
)]
fn assert_exact(img: &Image, x: i64, y: i64, what: &str) {
    for j in 0..i64::from(img.height()) {
        for i in 0..i64::from(img.width()) {
            let at = ((j * i64::from(img.width()) + i) * 3) as usize;
            assert_eq!(
                img.as_bytes()[at..at + 3],
                pixel(x + i, y + j),
                "{what}: ({i}, {j})"
            );
        }
    }
}

/// Full-resolution tiles (no resize: read 1:1) are the slide's pixels from where the geometry
/// says, the first, inner and last column and row, with and without overlap, tiles larger
/// than the slide included.
#[rstest]
#[case::small_tiles(100, 60, 16, 0)]
#[case::overlap(100, 60, 16, 1)]
#[case::odd_tiles_wide_overlap(100, 60, 7, 3)]
#[case::one_pixel_tiles(9, 5, 1, 0)]
#[case::one_pixel_tiles_overlap(9, 5, 1, 1)]
#[case::tiles_larger_than_the_slide(100, 60, 1000, 5)]
#[case::overlap_equal_to_the_tile(100, 60, 4, 4)]
#[allow(
    clippy::cast_sign_loss,
    reason = "tile origins of a small slide are not negative"
)]
fn full_resolution_tiles_are_exact(
    engine: Engine,
    #[case] w: u32,
    #[case] h: u32,
    #[case] tile: u32,
    #[case] overlap: u32,
) {
    let (s, _d) = slide(&engine, w, h);
    let dz = DeepZoom::new(
        &s,
        DeepZoomOptions::default()
            .with_tile_size(tile)
            .with_overlap(overlap),
    )
    .unwrap();
    let top = dz.level_count() - 1;
    assert_eq!(dz.level_dimensions()[top], (u64::from(w), u64::from(h)));
    let (cols, rows) = dz.level_tiles()[top];
    assert_eq!(
        (cols, rows),
        (u64::from(w.div_ceil(tile)), u64::from(h.div_ceil(tile)))
    );
    let (t, o) = (u64::from(tile), u64::from(overlap));
    for col in [0, cols / 2, cols - 1] {
        for row in [0, rows / 2, rows - 1] {
            let r = dz.tile_region(top, col, row).unwrap();
            // deepzoom.py: from t * i minus the overlap (not before 0) to t * (i + 1) plus it
            // (not past the end)
            let (x0, x1) = (
                (t * col).saturating_sub(o),
                (t * (col + 1) + o).min(u64::from(w)),
            );
            let (y0, y1) = (
                (t * row).saturating_sub(o),
                (t * (row + 1) + o).min(u64::from(h)),
            );
            let (x0, x1) = if col == cols - 1 {
                (x0, u64::from(w))
            } else {
                (x0, x1)
            };
            let (y0, y1) = if row == rows - 1 {
                (y0, u64::from(h))
            } else {
                (y0, y1)
            };
            assert_eq!(
                (
                    r.level,
                    r.x as u64,
                    r.y as u64,
                    u64::from(r.tile_width),
                    u64::from(r.tile_height)
                ),
                (0, x0, y0, x1 - x0, y1 - y0),
                "tile {col},{row}"
            );
            let img = dz.tile(top, col, row).unwrap();
            assert_eq!((img.width(), img.height()), (r.tile_width, r.tile_height));
            assert_exact(&img, r.x, r.y, &format!("tile {col},{row}"));
        }
    }
}

/// An overlap larger than the tile size is refused: a tile would reach past its neighbour, and
/// no viewer can place it (an overlap equal to the tile size is `full_resolution_tiles_are_exact`).
#[rstest]
#[case::one_over(2, 3)]
#[case::five_times(1, 5)]
#[case::largest(1, u32::MAX)]
fn overlaps_larger_than_tiles_are_refused(engine: Engine, #[case] tile: u32, #[case] overlap: u32) {
    let (s, _d) = slide(&engine, 100, 20);
    let dz = DeepZoom::new(
        &s,
        DeepZoomOptions::default()
            .with_tile_size(tile)
            .with_overlap(overlap),
    );
    match dz {
        Err(Error::InvalidRequest(InvalidRequest::Settings(m))) => assert_eq!(
            m,
            format!("Deep Zoom overlap {overlap} larger than the tile size {tile}")
        ),
        other => panic!("{:?}", other.map(|d| d.level_count())),
    }
}

/// A tile whose overlaps reach past a 1001 px level ends at its edges: the whole level, with its
/// pixels, blocking and async.
#[rstest]
fn a_tile_whose_overlaps_pass_its_level_is_the_level(engine: Engine) {
    let (s, _d) = slide(&engine, 1001, 1001);
    let dz = DeepZoom::new(
        &s,
        DeepZoomOptions::default()
            .with_tile_size(500)
            .with_overlap(500),
    )
    .unwrap();
    let top = dz.level_count() - 1;
    let r = dz.tile_region(top, 1, 1).unwrap();
    assert_eq!(
        (r.x, r.y, r.width, r.height, r.tile_width, r.tile_height),
        (0, 0, 1001, 1001, 1001, 1001)
    );
    for t in [dz.tile(top, 1, 1), block_on(dz.tile_async(top, 1, 1))] {
        let t = t.unwrap();
        assert_eq!((t.width(), t.height()), (1001, 1001));
        assert_exact(&t, 0, 0, "the level");
    }
}

/// A tile larger than `Limits::read_bytes` is refused before anything is read or allocated: tiles
/// and overlaps of 2^30 pixels on a level of 2^31, the largest a slide has (its tiles absent),
/// whose inner tile is as wide as the level.
#[rstest]
fn tiles_of_huge_overlap_are_refused(engine: Engine) {
    let d = TempDir::new("dz-huge");
    let p = d.0.join("huge.tif");
    // one row of 32768 absent 65536 x 16 tiles
    let tags = [(322, 4, 1, 1 << 16), (323, 4, 1, 16)];
    std::fs::write(
        &p,
        tiled_tiff(1 << 31, 16, 1 << 16, &tags, |_, _| Vec::new()),
    )
    .unwrap();
    let s = engine.open(&p).unwrap();
    let dz = DeepZoom::new(
        &s,
        DeepZoomOptions::default()
            .with_tile_size((1 << 30) - 1)
            .with_overlap((1 << 30) - 1),
    )
    .unwrap();
    let top = dz.level_count() - 1;
    let reads = engine.stats().tiles.misses;
    refused(&dz.tile(top, 1, 0), 1 << 31, 16);
    refused(&block_on(dz.tile_async(top, 1, 0)), 1 << 31, 16);
    assert_eq!(engine.stats().tiles.misses, reads, "nothing read");
}

/// A 1 x 1 slide: one level of one tile, its pixel; the tiles and levels past it are errors
/// naming them.
#[rstest]
fn a_one_pixel_slide(engine: Engine, #[values(1, 254)] tile: u32, #[values(0, 1)] overlap: u32) {
    let (s, _d) = slide(&engine, 1, 1);
    let dz = DeepZoom::new(
        &s,
        DeepZoomOptions::default()
            .with_tile_size(tile)
            .with_overlap(overlap),
    )
    .unwrap();
    assert_eq!(dz.level_count(), 1);
    assert_eq!(dz.level_dimensions(), [(1, 1)]);
    assert_eq!(dz.level_tiles(), [(1, 1)]);
    assert_eq!(dz.tile_count(), 1);
    let img = dz.tile(0, 0, 0).unwrap();
    assert_eq!((img.width(), img.height()), (1, 1));
    assert_exact(&img, 0, 0, "the pixel");
    assert!(matches!(
        dz.tile(0, 1, 0),
        Err(Error::InvalidRequest(InvalidRequest::DeepZoomTile {
            level: 0,
            col: 1,
            row: 0,
            cols: 1,
            rows: 1,
            ..
        }))
    ));
    assert!(matches!(
        dz.tile(0, 0, u64::MAX),
        Err(Error::InvalidRequest(InvalidRequest::DeepZoomTile {
            row: u64::MAX,
            ..
        }))
    ));
    assert!(matches!(
        dz.tile(1, 0, 0),
        Err(Error::InvalidRequest(InvalidRequest::DeepZoomLevel {
            level: 1,
            levels: 1,
            ..
        }))
    ));
    assert!(matches!(
        dz.tile(usize::MAX, 0, 0),
        Err(Error::InvalidRequest(InvalidRequest::DeepZoomLevel {
            levels: 1,
            ..
        }))
    ));
    let t = dz.thumbnail(500, 500).unwrap();
    assert_eq!(
        (t.width(), t.height()),
        (1, 1),
        "never larger than the slide"
    );
}

/// Thumbnail sizes: 0 is refused; a box larger than the slide gives the slide's size; the
/// aspect ratio is kept, each side at least 1 px.
#[rstest]
#[case::no_width(0, 10, None)]
#[case::no_height(10, 0, None)]
#[case::larger_than_the_slide(5000, 5000, Some((300, 30)))]
#[case::widest(u32::MAX, 3, Some((30, 3)))]
#[case::tallest(1, u32::MAX, Some((1, 1)))]
#[case::square(150, 150, Some((150, 15)))]
fn thumbnail_sizes(
    engine: Engine,
    #[case] mw: u32,
    #[case] mh: u32,
    #[case] want: Option<(u32, u32)>,
    #[values(false, true)] composed: bool,
) {
    let (s, _d) = slide(&engine, 300, 30);
    let dz = DeepZoom::new(
        &s,
        DeepZoomOptions::default().with_composed_levels(composed),
    )
    .unwrap();
    match (dz.thumbnail(mw, mh), want) {
        (Err(Error::InvalidRequest(InvalidRequest::Settings(m))), None) => {
            assert!(m.contains("at least 1x1"), "{m}");
        }
        (Ok(t), Some(size)) => assert_eq!((t.width(), t.height()), size),
        (got, want) => panic!("{:?} for {want:?}", got.map(|t| (t.width(), t.height()))),
    }
}

/// A thumbnail of more pixels than allowed is refused by that limit, which names its pixels,
/// with and without composed levels; the read limit is not the one passed.
#[rstest]
fn a_thumbnail_of_too_many_pixels_names_its_own_limit(#[values(false, true)] composed: bool) {
    let engine = Engine::builder().build().unwrap();
    let (s, _d) = slide(&engine, 4097, 4096);
    let dz = DeepZoom::new(
        &s,
        DeepZoomOptions::default().with_composed_levels(composed),
    )
    .unwrap();
    let e = dz.thumbnail(5000, 5000).unwrap_err();
    assert!(
        matches!(
            e,
            Error::LimitExceeded {
                limit: Limit::ThumbnailPixels,
                value: 16_781_312,
                max: 16_777_216,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(e.kind(), ErrorKind::Caller);
}

/// Every tile of every level read by 8 threads at once, composed levels on (blocks made once
/// for concurrent callers): the same tiles as read one by one.
#[rstest]
#[timeout(std::time::Duration::from_secs(300))]
fn concurrent_tiles_match_sequential_tiles(engine: Engine, #[values(false, true)] composed: bool) {
    let (s, _d) = slide(&engine, 1000, 600);
    let dz = DeepZoom::new(
        &s,
        DeepZoomOptions::default()
            .with_tile_size(200)
            .with_overlap(1)
            .with_composed_levels(composed),
    )
    .unwrap();
    let all: Vec<(usize, u64, u64)> = (0..dz.level_count())
        .flat_map(|z| {
            let (c, r) = dz.level_tiles()[z];
            (0..r).flat_map(move |row| (0..c).map(move |col| (z, col, row)))
        })
        .collect();
    engine.clear();
    let concurrent: Vec<u64> = std::thread::scope(|scope| {
        let hs: Vec<_> = (0..8)
            .map(|t| {
                let (dz, all) = (&dz, &all);
                scope.spawn(move || {
                    (t..all.len())
                        .step_by(8)
                        .map(|i| {
                            let (z, c, r) = all[i];
                            (i, hash(dz.tile(z, c, r).unwrap().as_bytes()))
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut v: Vec<(usize, u64)> = hs.into_iter().flat_map(|h| h.join().unwrap()).collect();
        v.sort();
        v.into_iter().map(|(_, h)| h).collect()
    });
    engine.clear();
    for (i, &(z, c, r)) in all.iter().enumerate() {
        assert_eq!(
            hash(dz.tile(z, c, r).unwrap().as_bytes()),
            concurrent[i],
            "level {z} tile {c},{r}"
        );
    }
}

/// Objects in memory whose ranged GETs fail while `failing` is set (a broken network).
struct Faulty {
    data: Bytes,
    failing: AtomicBool,
}

/// The one version of the object.
fn version(len: usize) -> Version {
    Version::Object {
        etag: "v1".into(),
        len: u64::try_from(len).unwrap(),
    }
}

impl Faulty {
    fn fault(&self, key: &str) -> lamelle_core::Result<()> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(StorageError::of(StorageClass::Other, key).into());
        }
        Ok(())
    }
}

impl Backend for Faulty {
    fn head<'a>(&'a self, _: &'a str) -> BoxFut<'a, lamelle_core::Result<ObjectMeta>> {
        let meta = ObjectMeta {
            len: u64::try_from(self.data.len()).unwrap(),
            version: Some(version(self.data.len())),
        };
        Box::pin(async move { Ok(meta) })
    }

    fn open<'a>(
        &'a self,
        _: &'a str,
        first: u64,
        _: Option<&'a Version>,
    ) -> BoxFut<'a, lamelle_core::Result<Opened>> {
        let n = usize::try_from(first).unwrap().min(self.data.len());
        let opened = Opened::Fresh {
            meta: ObjectMeta {
                len: u64::try_from(self.data.len()).unwrap(),
                version: Some(version(self.data.len())),
            },
            first: self.data.slice(..n),
        };
        Box::pin(async move { Ok(opened) })
    }

    fn get_ranges<'a>(
        &'a self,
        key: &'a str,
        _: Option<&'a Version>,
        ranges: &'a [Range<u64>],
    ) -> BoxFut<'a, lamelle_core::Result<Vec<Bytes>>> {
        Box::pin(async move {
            self.fault(key)?;
            Ok(ranges
                .iter()
                .map(|r| {
                    let start = usize::try_from(r.start).unwrap();
                    let end = usize::try_from(r.end).unwrap().min(self.data.len());
                    self.data.slice(start..end)
                })
                .collect())
        })
    }

    fn list<'a>(&'a self, _: &'a str, _: usize) -> BoxFut<'a, lamelle_core::Result<Vec<Entry>>> {
        Box::pin(async move { Ok(Vec::new()) })
    }
}

/// Deep Zoom over an object store whose requests fail: the tiles fail with the store's error;
/// once it answers, every tile is the one read from the local file (no failed block kept).
#[rstest]
#[timeout(std::time::Duration::from_secs(300))]
fn tiles_after_a_failing_store_are_exact(engine: Engine, #[values(false, true)] composed: bool) {
    let (local, _d) = slide(&engine, 1000, 600);
    let store = Arc::new(Faulty {
        data: Bytes::from(tiff_bytes(1000, 600, 16)),
        failing: AtomicBool::new(false),
    });
    let dir = engine
        .backend_dir(Arc::clone(&store) as Arc<dyn Backend>, "dz")
        .unwrap();
    let remote = engine.open(Location::Dir(dir, "slide.tif".into())).unwrap();
    let options = DeepZoomOptions::default().with_composed_levels(composed);
    let (a, b) = (
        DeepZoom::new(&local, options).unwrap(),
        DeepZoom::new(&remote, options).unwrap(),
    );
    let tiles: Vec<(usize, u64, u64)> = (0..b.level_count()).map(|z| (z, 0, 0)).collect();
    engine.clear();
    store.failing.store(true, Ordering::SeqCst);
    for &(z, c, r) in &tiles {
        let e = b.tile(z, c, r).map(|t| t.width()).unwrap_err();
        assert!(
            matches!(e.root(), Error::Storage(s) if s.location.contains("slide.tif")),
            "level {z}: {e:?}"
        );
    }
    store.failing.store(false, Ordering::SeqCst);
    for &(z, c, r) in &tiles {
        assert_eq!(
            hash(b.tile(z, c, r).unwrap().as_bytes()),
            hash(a.tile(z, c, r).unwrap().as_bytes()),
            "level {z}"
        );
    }
}
