//! Deep Zoom composed levels without a block cache (an engine whose Deep Zoom cache is 0,
//! feature `deepzoom`): blocks made again for every tile, the same pixels.

use lamelle::{ByteSize, DeepZoomOptions, Engine, ReadRequest, blocking::DeepZoom};
use lamelle_testkit::slides::write_tiff;

/// FNV-1a of the bytes: equal pixels, equal hashes.
fn hash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &v| {
        (h ^ u64::from(v)).wrapping_mul(0x100_0000_01b3)
    })
}

#[test]
#[allow(
    clippy::cast_possible_truncation,
    reason = "offsets in a small test level"
)]
fn composed_levels_without_a_block_cache() {
    let engine = Engine::builder()
        .deepzoom_cache(ByteSize::bytes(0))
        .build()
        .unwrap();
    let (p, _dir) = write_tiff("dz-no-blocks", 1500, 1000, 128);
    let s = engine.open_blocking(&p).unwrap();
    let options = |tile_size, overlap| {
        DeepZoomOptions::builder()
            .tile_size(tile_size)
            .overlap(overlap)
            .composed_levels(true)
            .build()
    };
    let whole = DeepZoom::new(&s, options(1024, 0)).unwrap();
    let small = DeepZoom::new(&s, options(100, 1)).unwrap();
    let z = (0..whole.level_count())
        .rev()
        .find(|&z| whole.composed(z))
        .unwrap();
    assert!(small.composed(z) && z >= 3);
    for z in (0..=z).rev() {
        let w = whole.tile(z, 0, 0).unwrap();
        assert_eq!(
            hash(w.as_bytes()),
            hash(whole.tile(z, 0, 0).unwrap().as_bytes())
        );
        let (lw, lh) = whole.level_dimensions()[z];
        assert_eq!((u64::from(w.width()), u64::from(w.height())), (lw, lh));
        // every tile of the small pyramid is its part of the whole level
        let (cols, rows) = small.level_tiles()[z];
        for row in 0..rows {
            for col in 0..cols {
                let t = small.tile(z, col, row).unwrap();
                let x = (col * 100).saturating_sub(u64::from(col > 0)) as usize;
                let y = (row * 100).saturating_sub(u64::from(row > 0)) as usize;
                let n = t.width() as usize * 3;
                for j in 0..t.height() as usize {
                    let at = ((y + j) * w.width() as usize + x) * 3;
                    assert_eq!(
                        &t.as_bytes()[j * n..][..n],
                        &w.as_bytes()[at..][..n],
                        "level {z} tile {col},{row} row {j}"
                    );
                }
            }
        }
    }
    let t = whole.thumbnail(200, 200).unwrap();
    assert_eq!((t.width(), t.height()), (200, 133));
    let stats = engine.stats().deepzoom;
    assert_eq!((stats.bytes, stats.entries), (0, 0), "no block cache");
    assert!(stats.misses > 0, "blocks were made");
    // the slide's own reads are not blocks
    let _ = s
        .read(
            ReadRequest::builder()
                .location(0, 0)
                .level(0)
                .size(8, 8)
                .build(),
        )
        .unwrap();
    assert_eq!(engine.stats().deepzoom.bytes, 0);
}
