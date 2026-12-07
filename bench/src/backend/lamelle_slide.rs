//! lamelle on the bench's engine ([`lamelle_engine`], its caches
//! emptied by [`clear_caches`](super::clear_caches)).
//!
//! A region is read as a window ([`Slide::read`]), with the blocking or the async API.

use std::sync::atomic::{AtomicUsize, Ordering};

use lamelle::{Location, PixelFormat, ReadRequest, Region as Window, Slide};

use super::{Backend, Library};
use crate::{
    scan::{LevelInfo, Region},
    setup::lamelle_engine,
};

/// Opens on the run's engine so far.
static RUN_OPENS: AtomicUsize = AtomicUsize::new(0);

/// How many slides this process opened on the run's engine ([`LamelleSlide::open`]): 0 at the start of
/// a run's first pass, whatever was measured or checked before it.
pub fn run_opens() -> usize {
    RUN_OPENS.load(Ordering::Relaxed)
}

pub struct LamelleSlide(pub Slide);

impl LamelleSlide {
    /// A local path, or an object-store URL (`s3://bucket/key`), on the run's engine.
    pub fn open(location: impl Into<Location>) -> Option<LamelleSlide> {
        RUN_OPENS.fetch_add(1, Ordering::Relaxed);
        lamelle_engine().open(location).ok().map(LamelleSlide)
    }

    /// [`LamelleSlide::open`] on another engine ([`side_engine`](crate::side_engine)).
    pub fn open_on(
        engine: &lamelle::Engine,
        location: impl Into<Location>,
    ) -> Option<LamelleSlide> {
        engine.open(location).ok().map(LamelleSlide)
    }

    fn window(r: &Region) -> ReadRequest {
        Window::level(r.level as usize, r.x, r.y, r.w, r.h)
    }
}

impl Backend for LamelleSlide {
    fn library(&self) -> Library {
        Library::Lamelle
    }

    fn levels(&self) -> Vec<LevelInfo> {
        self.0
            .levels()
            .iter()
            .map(|l| LevelInfo {
                width: l.width,
                height: l.height,
                downsample: l.downsample,
            })
            .collect()
    }

    fn mpp(&self) -> Option<f64> {
        self.0.info().mpp.map(|m| m.0)
    }

    fn try_read(&self, r: &Region) -> Result<usize, String> {
        self.0
            .read(Self::window(r))
            .map(|i| i.as_bytes().len())
            .map_err(|e| e.to_string())
    }

    fn try_read_rgb(&self, r: &Region) -> Result<Vec<u8>, String> {
        self.0
            .read(Self::window(r).format(PixelFormat::Rgb8))
            .map(|i| i.into_bytes())
            .map_err(|e| e.to_string())
    }

    fn as_lamelle(&self) -> Option<&Slide> {
        Some(&self.0)
    }
}

/// Where a piece of a pixel check comes from: a window of a level.
#[derive(Clone, Copy, Debug)]
pub enum PieceAt {
    Window {
        level: u32,
        x: i64,
        y: i64,
        w: u32,
        h: u32,
    },
}

/// What one way of reading produced for a pixel check: RGB bytes, rows packed.
#[derive(Clone, Debug)]
pub struct Piece {
    pub at: PieceAt,
    pub rgb: Vec<u8>,
}

fn window_of(r: &Region) -> PieceAt {
    PieceAt::Window {
        level: r.level,
        x: r.x,
        y: r.y,
        w: r.w,
        h: r.h,
    }
}

impl LamelleSlide {
    /// The pixels of `rs` read the way this process reads (the async API when `rt` is
    /// given), for a pixel check against another reader of the same pieces. Returns the
    /// pieces, and how many were left out (none: kept for the callers' reports).
    pub fn pieces(
        &self,
        rs: &[Region],
        rt: Option<&tokio::runtime::Runtime>,
    ) -> Result<(Vec<Piece>, usize), String> {
        let e = |e: lamelle::Error| e.to_string();
        let mut out = Vec::new();
        let skipped = 0;
        for r in rs {
            let img = on(rt, self.0.read_async(Self::window(r)), || {
                self.0.read(Self::window(r))
            })
            .map_err(e)?;
            out.push(Piece {
                at: window_of(r),
                rgb: img.into_bytes(),
            });
        }
        Ok((out, skipped))
    }
}

/// `fut` on `rt` when given (the async API), else `sync` on this thread.
fn on<T>(
    rt: Option<&tokio::runtime::Runtime>,
    fut: impl Future<Output = T>,
    sync: impl FnOnce() -> T,
) -> T {
    match rt {
        Some(rt) => rt.block_on(fut),
        None => sync(),
    }
}
