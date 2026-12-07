//! What a decoder works with: the back-ends and tables of its codec set, the buffers and limits
//! of its core ([`Env`]), and the RGB image it returns ([`Tile`]).

use crate::core::{
    buf::{BufPool, PoolBuf},
    chunk::Chunk,
    error::Result,
    geom::Size,
    limits::Limits,
    pixel::SampleLayout,
};

use super::ycbcr::Tables;

/// One decode's view of its codec set and core. Copied into every decoder call.
#[derive(Clone, Copy)]
pub(crate) struct Env<'a> {
    /// libjpeg-turbo decodes JPEG; zune-jpeg otherwise.
    pub turbo: bool,
    /// OpenJPEG decodes JPEG 2000; dicom-toolkit-jpeg2000 otherwise.
    pub openjpeg: bool,
    pub tables: &'a Tables,
    pub bufs: &'a BufPool,
    pub limits: &'a Limits,
    /// Threads a large JPEG 2000 tile decoded alone may use (OpenJPEG's own): the decode
    /// pool's when the read is the only one in progress, 1 otherwise.
    pub cores: usize,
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

    /// The pure-Rust back-ends.
    pub(crate) fn env(&self) -> Env<'_> {
        Env {
            turbo: false,
            openjpeg: false,
            tables: &self.tables,
            bufs: &self.bufs,
            limits: &self.limits,
            cores: 1,
        }
    }

    /// The C back-ends that are built: libjpeg-turbo and OpenJPEG.
    pub(crate) fn native(&self) -> Env<'_> {
        Env {
            turbo: cfg!(feature = "turbojpeg"),
            openjpeg: cfg!(feature = "openjpeg"),
            ..self.env()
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
