//! What a decoder works with: the tables of its codec set, the buffers and limits
//! of its core ([`Env`]), and the RGB image it returns ([`Tile`]).

use crate::core::{
    buf::{BufPool, PoolBuf},
    chunk::Chunk,
    error::Result,
    geom::{Rect, Size},
    limits::Limits,
    pixel::SampleLayout,
};

use super::ycbcr::Tables;

/// One decode's view of its codec set and core. Copied into every decoder call.
#[derive(Clone, Copy)]
pub(crate) struct Env<'a> {
    pub tables: &'a Tables,
    pub bufs: &'a BufPool,
    pub limits: &'a Limits,
}

/// A decoded RGB image, three bytes a pixel, rows packed.
pub(crate) struct Tile {
    pub width: u32,
    pub height: u32,
    pub data: PoolBuf<u8>,
}

impl Tile {
    pub(crate) fn new(width: u32, height: u32, data: PoolBuf<u8>) -> Tile {
        debug_assert_eq!(data.len(), width as usize * height as usize * 3);
        Tile {
            width,
            height,
            data,
        }
    }

    /// A tile of pixels in a buffer of no pool (zeroed or collected, not recycled).
    pub(crate) fn vec(width: u32, height: u32, data: Vec<u8>) -> Tile {
        Tile::new(width, height, PoolBuf::detached(data))
    }

    /// The pixels of `region` (see [`clip`]), copied out; the tile itself when the region
    /// holds all of it.
    pub(crate) fn crop(self, env: Env<'_>, region: Rect) -> Tile {
        let (x, y, w, h) = clip(region, self.width, self.height);
        if (x, y, w, h) == (0, 0, self.width, self.height) {
            return self;
        }
        // a region that misses the picture, or a picture of no pixel: no row to cut
        if w == 0 || h == 0 {
            return Tile::new(w, h, env.bufs.empty::<u8>(0));
        }
        let (row, from) = (self.width as usize * 3, x as usize * 3);
        let n = w as usize * h as usize * 3;
        let mut out = env.bufs.empty::<u8>(n);
        for r in self
            .data
            .chunks_exact(row)
            .skip(y as usize)
            .take(h as usize)
        {
            out.extend_from_slice(&r[from..from + w as usize * 3]);
        }
        Tile::new(w, h, out)
    }

    /// The chunk of these pixels, checked to fill its size.
    pub(crate) fn into_chunk(self) -> Result<Chunk> {
        Chunk::U8 {
            size: Size {
                w: self.width,
                h: self.height,
            },
            layout: SampleLayout::RGB8,
            data: self.data,
        }
        .checked()
    }
}

/// A decoded image of one sample a pixel, rows packed: a plane of a [`Codec::Planes`] tile.
///
/// [`Codec::Planes`]: crate::core::source::Codec::Planes
pub(crate) struct Grey {
    pub width: u32,
    pub height: u32,
    pub data: PoolBuf<u8>,
}

/// The part of a `width` x `height` picture that `region` covers, as its left column, top row,
/// width and height: the region cut to the picture, of no width or height when it misses it.
pub(crate) fn clip(region: Rect, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let axis = |at: i64, len: u32, size: u32| {
        let size = i64::from(size);
        let a = at.clamp(0, size);
        let b = at.saturating_add(i64::from(len)).clamp(a, size);
        // both within 0..=size, a u32
        (a as u32, (b - a) as u32)
    };
    let (x, w) = axis(region.x, region.w, width);
    let (y, h) = axis(region.y, region.h, height);
    (x, y, w, h)
}

/// The parts a test's decoder call borrows: tables, buffers and limits of their own.
#[cfg(test)]
pub(crate) struct TestEnv {
    pub tables: Tables,
    pub bufs: BufPool,
    pub limits: Limits,
}

#[cfg(test)]
impl TestEnv {
    pub(crate) fn new() -> TestEnv {
        TestEnv {
            tables: Tables::new(),
            bufs: BufPool::new(1 << 20),
            limits: Limits::DEFAULT,
        }
    }

    pub(crate) fn env(&self) -> Env<'_> {
        Env {
            tables: &self.tables,
            bufs: &self.bufs,
            limits: &self.limits,
        }
    }
}

/// A decoded tile as the codec tests read it: its pixels in a plain vector.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct TestTile {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

#[cfg(test)]
impl From<Tile> for TestTile {
    fn from(t: Tile) -> TestTile {
        TestTile {
            width: t.width,
            height: t.height,
            data: t.data.into_vec(),
        }
    }
}
