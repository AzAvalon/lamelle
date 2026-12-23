//! The pool job that composes a piece, shrunk when the read is reduced.

use std::sync::Arc;

use super::{pool::DecodeJob, unit::Piece};
use crate::core::{
    buf::PoolBuf,
    chunk::Chunk,
    error::{CorruptKind, InvalidRequest, Result, corrupt},
    geom::{Rect, Size},
    limits::Limits,
    pixel::{SampleLayout, box_downscale_rgb8},
    plan::{PlanError, Tables},
    source::{CacheClass, DecodeCx, DerivedKey, Input, Synthesize},
};

/// A piece derived at full size for a read at 1/2^`shift`, shrunk by the box mean as a rebuilt
/// tile is shrunk. An absent piece (nothing rebuilt) stays absent.
fn shrink_derived(chunk: Chunk, shift: u8) -> Result<Chunk> {
    if shift == 0 {
        return Ok(chunk);
    }
    match chunk {
        Chunk::Absent => Ok(Chunk::Absent),
        Chunk::U8 { size, layout, data } if layout == SampleLayout::RGB8 => {
            let d = 1u32 << shift.min(3);
            let (w, h, px) = box_downscale_rgb8(size.w, size.h, &data, d).ok_or_else(|| {
                corrupt(
                    CorruptKind::Inconsistent,
                    "a rebuilt chunk does not hold its pixels",
                )
            })?;
            Chunk::U8 {
                size: Size { w, h },
                layout,
                data: PoolBuf::detached(px),
            }
            .checked()
        }
        _ => Err(InvalidRequest::Reduce { shift }.into()),
    }
}

/// The pool job composing `piece` from `inputs`. A piece standing for a reduced stored
/// chunk is shrunk in the same job, on the pool when the job is: an async caller never shrinks
/// on its own thread.
pub(super) fn compose_job(
    piece: &Piece,
    inputs: Vec<Arc<Chunk>>,
    limits: Option<Arc<Limits>>,
) -> DecodeJob {
    let synth: Arc<dyn Synthesize> = if piece.shrink > 0 {
        Arc::new(Shrunk {
            inner: Arc::clone(&piece.synth),
            shift: piece.shrink,
        })
    } else {
        Arc::clone(&piece.synth)
    };
    DecodeJob::Compose {
        synth,
        piece: piece.rect,
        inputs,
        limits,
    }
}

/// A synthesizer whose pieces are shrunk by 2^`shift` after `inner` composes them: a rebuilt
/// chunk of a reduced read ([`shrink_derived`]), run as one compose job.
struct Shrunk {
    inner: Arc<dyn Synthesize>,
    shift: u8,
}

impl Synthesize for Shrunk {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        self.inner.pieces(rect, out);
    }

    fn key(&self, piece: Rect) -> DerivedKey {
        self.inner.key(piece)
    }

    fn variant(&self) -> u32 {
        self.inner.variant()
    }

    fn cache(&self) -> CacheClass {
        self.inner.cache()
    }

    fn inputs(&self, piece: Rect, t: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        self.inner.inputs(piece, t)
    }

    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        shrink_derived(self.inner.compose(piece, got, cx)?, self.shift)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{meter::Hold, pool::DecodePool, unit::Flight},
        *,
    };
    use crate::core::{buf::BufPool, task::block_on};

    /// Paints a 16 x 16 ramp whatever it is asked.
    struct Ramp16;

    impl Synthesize for Ramp16 {
        fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
            out.push(rect);
        }
        fn key(&self, _: Rect) -> DerivedKey {
            DerivedKey::Uncached
        }
        fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
            Ok(Vec::new())
        }
        fn compose(&self, piece: Rect, _: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
            let data: Vec<u8> = (0..piece.w * piece.h * 3)
                .map(|v| u8::try_from(v % 251).unwrap_or(0))
                .collect();
            Ok(Chunk::U8 {
                size: piece.size(),
                layout: SampleLayout::RGB8,
                data: cx.bufs.pixels_from(&data),
            })
        }
    }

    /// The job of a piece standing for a reduced chunk shrinks it itself: run on a pool
    /// thread (or wherever the job runs), it returns the shrunk chunk, so nothing is left to do
    /// on the producer's thread.
    #[test]
    fn a_rebuilt_chunk_is_shrunk_inside_its_job() {
        let pool = DecodePool::new(
            1,
            Arc::new(super::super::checks::Pattern {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
            BufPool::new(0),
            Limits::default(),
        )
        .unwrap();
        for (shrink, side) in [(0u8, 16u32), (1, 8), (3, 2)] {
            let piece = Piece {
                flight: Flight::alone(None),
                rect: Rect::new(16, 0, 16, 16),
                synth: Arc::new(Ramp16),
                inputs: None,
                shrink,
                hold: Hold::default(),
            };
            let got = block_on(pool.submit(compose_job(&piece, Vec::new(), None))).unwrap();
            assert_eq!(
                got.size(),
                Some(Size { w: side, h: side }),
                "shrink {shrink}"
            );
        }
    }
}
