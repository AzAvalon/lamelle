//! What placed levels share: their items are charged against [`Limits::tile_table_bytes`]
//! before they are built, as a table read from the file is; data regions known at open.

use std::{mem::size_of, sync::Arc};

use crate::core::{
    error::Result,
    geom::Region,
    plan::{PlanError, Tables},
    source::{ChunkIndex, DataRegions, Layout, Placed, SpatialIndex},
};

use super::OpenCtx;

/// Bytes one item takes before its level's spatial index: three items, for the list a driver
/// builds (grown by doubling: at most twice the items, the previous buffer alive while it grows)
/// and the level's `Arc<[Placed]>` it is copied to. BIF's list of 32-byte places, sorted
/// before its items are made, fits in the same (at most 64 and 48 bytes an item at once). The
/// index is charged apart, by [`OpenCtx::placed`], from what it will hold.
pub(crate) const ITEM_BYTES: u64 = 3 * size_of::<Placed>() as u64;

/// Bytes the spatial indices of `n` items over `levels` placed levels take when each item sits
/// in a bucket of its own: the most such indices of items of at most 512 pixels on the bucket
/// grid are charged, each level's maps with them (tests: a budget that holds a small slide's
/// items and their indices).
#[cfg(test)]
pub(crate) fn index_roof(n: u64, levels: u64) -> u64 {
    use crate::core::geom::{Point, Rect};
    let items: Vec<Placed> = (0..n)
        .map(|i| Placed {
            dst: Rect::new(512 * i64::try_from(i).unwrap(), 0, 1, 1),
            src: Point::default(),
            chunk: i,
        })
        .collect();
    SpatialIndex::bytes_for(&items) + levels.saturating_sub(1) * SpatialIndex::bytes_for(&[])
}

/// The least `tile_table_bytes` under which `open` opens (searched up to 1 GiB), and the slide
/// it opens; every budget below fails with `LimitExceeded` on `tile_table_bytes` (tests).
#[cfg(test)]
pub(crate) fn least_table_budget(
    open: impl Fn(u64) -> Result<crate::api::Slide>,
) -> (u64, crate::api::Slide) {
    use crate::core::error::{Error, Limit};
    // a budget of 0 is refused as a setting
    let (mut lo, mut hi) = (1u64, 1u64 << 30);
    let mut opened = open(hi).unwrap_or_else(|e| panic!("under {hi}: {e}"));
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match open(mid) {
            Ok(s) => (hi, opened) = (mid, s),
            Err(Error::LimitExceeded {
                limit: Limit::TileTableBytes,
                ..
            }) => lo = mid + 1,
            Err(e) => panic!("under {mid}: {e}"),
        }
    }
    (hi, opened)
}

/// What `s`'s placed levels are charged: their items ([`ITEM_BYTES`] each) and their spatial
/// indices ([`SpatialIndex::bytes_for`]); and how many levels are placed (tests).
#[cfg(test)]
pub(crate) fn placed_charge(s: &crate::api::Slide) -> (u64, usize) {
    let mut placed = 0;
    let charge = s
        .state()
        .desc
        .images
        .iter()
        .flat_map(|i| &i.levels)
        .filter_map(|l| match &l.layout {
            Layout::Placed { items, .. } => {
                Some(items.len() as u64 * ITEM_BYTES + SpatialIndex::bytes_for(items))
            }
            _ => None,
        })
        .inspect(|_| placed += 1)
        .sum();
    (charge, placed)
}

impl OpenCtx<'_> {
    /// Charges the items of a placed level, before the list of its `n` items is made.
    ///
    /// # Errors
    ///
    /// The tables of the slide would take more than [`Limits::tile_table_bytes`].
    pub(crate) fn charge_items(&self, n: u64) -> Result<()> {
        self.charge_table(n.saturating_mul(ITEM_BYTES))
    }

    /// The layout of a level of `items`, charged by [`OpenCtx::charge_items`]. Their spatial
    /// index is charged here, before it is built: an item sits in up to 64 of its buckets, its
    /// sides read from the file.
    ///
    /// # Errors
    ///
    /// The tables of the slide would take more than [`Limits::tile_table_bytes`].
    pub(crate) fn placed(&self, items: Vec<Placed>, index: Arc<dyn ChunkIndex>) -> Result<Layout> {
        self.charge_table(SpatialIndex::bytes_for(&items))?;
        let items: Arc<[Placed]> = items.into();
        let spatial = SpatialIndex::new(Arc::clone(&items));
        Ok(Layout::Placed {
            items,
            spatial,
            index,
        })
    }
}

/// The data regions of a level known at open: the scanned areas, where the level paints them.
pub(crate) struct Regions(pub(crate) Vec<Region>);

impl DataRegions for Regions {
    fn regions(&self, _: &Tables<'_>) -> std::result::Result<Vec<Region>, PlanError> {
        Ok(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::{
            error::{Error, Limit},
            geom::{Point, Rect},
            io::MemDir,
            limits::Limits,
            size::ByteSize,
            source::Loc,
        },
        formats::test_cx,
    };

    /// Whether the budget of the tables refused.
    fn refused<T>(r: Result<T>) -> bool {
        matches!(
            r,
            Err(Error::LimitExceeded {
                limit: Limit::TileTableBytes,
                ..
            })
        )
    }

    /// Everything an open holds adds up, whatever charges it, and no charge wraps.
    #[test]
    fn items_are_charged_against_the_table_budget() {
        let dir = MemDir::new();
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(10 * ITEM_BYTES),
            ..Limits::DEFAULT
        };
        let cx = test_cx(&dir, "s", &limits);
        cx.charge_items(6).unwrap();
        cx.charge_table(4 * ITEM_BYTES).unwrap();
        assert!(refused(cx.charge_items(1)));
        assert!(refused(cx.charge_items(u64::MAX)));
        assert!(refused(cx.charge_items(1)), "wrapped");
    }

    /// The index is charged from what it will hold, before it is built: 100 tiles of 4,096
    /// pixels on the bucket grid sit in 64 buckets each. A budget that holds the items but not
    /// their index refuses the level; one that holds both builds it.
    #[test]
    fn an_index_is_charged_before_it_is_built() {
        let tiles = || -> Vec<Placed> {
            (0..100)
                .map(|i| Placed {
                    dst: Rect::new(4096 * i, 0, 4096, 4096),
                    src: Point::default(),
                    chunk: i as u64,
                })
                .collect()
        };
        let index = SpatialIndex::bytes_for(&tiles());
        assert!(index >= 100 * 64 * 8, "{index}");
        let dir = MemDir::new();
        for missing in [1, 0] {
            let limits = Limits {
                tile_table_bytes: ByteSize::bytes(100 * ITEM_BYTES + index - missing),
                ..Limits::DEFAULT
            };
            let cx = test_cx(&dir, "s", &limits);
            cx.charge_items(100).unwrap();
            let layout = cx.placed(tiles(), Arc::new(NoTiles));
            if missing > 0 {
                assert!(refused(layout), "built past the budget");
                continue;
            }
            let Ok(Layout::Placed { items, spatial, .. }) = layout else {
                panic!("not placed");
            };
            assert_eq!(items.len(), 100);
            let first = spatial.query(Rect::new(0, 0, 200, 200), u64::MAX).unwrap();
            assert_eq!(first.collect::<Vec<_>>(), [0]);
        }
    }

    /// The index of a level whose tiles are never read.
    struct NoTiles;

    impl ChunkIndex for NoTiles {
        fn locate_many(
            &self,
            _: &[u64],
            _: &Tables<'_>,
            _: &mut Vec<Option<Loc>>,
        ) -> std::result::Result<(), PlanError> {
            Ok(())
        }
    }

    /// The local slides of the placed formats (`LAMELLE_TEST_DATA`; the local VMS is a grid).
    const REAL_PLACED: [&str; 14] = [
        "czi/Zeiss-5-Cropped.czi",
        "czi/Zeiss-5-Flat.czi",
        "czi/Zeiss-5-JXR.czi",
        "czi/Zeiss-5-SlidePreview-JXR.czi",
        "czi/Zeiss-5-SlidePreview-Zstd0.czi",
        "czi/Zeiss-5-SlidePreview-Zstd1-HiLo.czi",
        "czi/Zeiss-5-Uncompressed.czi",
        "fmt/vms0/CMU.vms",
        "fmt/mrxs0.mrxs",
        "fmt/bif0.bif",
        "fmt/bif-dp200.bif",
        "fmt/scn0.scn",
        "trestle/CMU-1/CMU-1.tif",
        "trestle/CMU-3/CMU-3.tif",
    ];

    /// Every local slide of a placed format opens under the default `tile_table_bytes`; what
    /// its placed levels are charged is printed, and is under a tenth of the budget. Each placed
    /// level read whole, and 64 windows of 1024 pixels, meet far fewer index entries than a read
    /// may look at (`plan::LOOKED_PER_TILE` a planned tile): no read of them is refused by it.
    #[test]
    #[ignore = "real slides: LAMELLE_TEST_DATA"]
    fn real_slides_open_under_the_default_budget() {
        use lamelle_testkit::slides::slide;
        let engine = crate::api::Engine::builder().threads(2).build().unwrap();
        let mut tight_reads = 0;
        for rel in REAL_PLACED {
            let s = engine
                .open(slide(rel))
                .unwrap_or_else(|e| panic!("{rel}: {e}"));
            let (charge, placed) = placed_charge(&s);
            eprintln!("{rel}: {placed} placed levels, charged {charge} bytes");
            let limits = Limits {
                planned_tiles: 4,
                ..Limits::DEFAULT
            };
            let tight = engine
                .open_with(
                    slide(rel),
                    crate::OpenOptions::default().with_limits(limits),
                )
                .unwrap();
            for (i, l) in s.state().desc.images[0].levels.iter().enumerate() {
                let Layout::Placed { spatial, .. } = &l.layout else {
                    continue;
                };
                let whole = Rect::new(
                    0,
                    0,
                    u32::try_from(l.extent.w).unwrap_or(u32::MAX),
                    u32::try_from(l.extent.h).unwrap_or(u32::MAX),
                );
                let hits = spatial.query(whole, u64::MAX).unwrap().count();
                let looked = spatial.entries_under(whole);
                let mut worst_tile = (0, 0);
                for (x, y) in (0..64).map(|k| (k * 1777 % 64, k * 4099 % 64)) {
                    let r = Rect::new(
                        (l.extent.w as i64) * x / 64,
                        (l.extent.h as i64) * y / 64,
                        1024,
                        1024,
                    );
                    let hits = spatial.query(r, u64::MAX).unwrap().count();
                    worst_tile = worst_tile.max((spatial.entries_under(r), hits));
                }
                eprintln!(
                    "  {rel} level {i}: whole level {hits} hits, {looked} entries; a 1024 window \
                     at most {worst_tile:?} (entries, hits)"
                );
                // the cap a read is held to (`plan::LOOKED_PER_TILE`), at the default
                let cap = 4 * Limits::DEFAULT.planned_tiles;
                assert!(looked <= cap && worst_tile.0 <= cap, "{rel} level {i}");
                let whole_read = Limits::DEFAULT.planned_tiles >= hits as u64;
                assert!(whole_read, "{rel} level {i}: {hits} hits");
                // windows of 512 at the origin and the centre, read under `planned_tiles` 4:
                // each planning 4 tiles at most reads
                let (cx, cy) = ((l.extent.w / 2) as i64, (l.extent.h / 2) as i64);
                for (x, y) in [(0, 0), (cx, cy)] {
                    let r = Rect::new(x, y, 512, 512);
                    let planned = spatial.query(r, u64::MAX).unwrap().count();
                    if planned > 4 {
                        continue;
                    }
                    let got = tight.read(crate::ReadRequest::at_level(i, x, y, 512, 512));
                    assert!(got.is_ok(), "{rel} level {i} at {x},{y}: {:?}", got.err());
                    tight_reads += 1;
                }
            }
            assert!(
                charge < Limits::DEFAULT.tile_table_bytes.as_bytes() / 10,
                "{rel}: {charge}"
            );
        }
        eprintln!("{tight_reads} reads of 4 planned tiles at most under planned_tiles 4");
        assert!(tight_reads > 20, "{tight_reads}");
    }
}
