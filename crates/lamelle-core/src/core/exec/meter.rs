//! What one read may cost: the pixels it decodes, and those it holds at once.
//!
//! A file declares the size of its chunks and where they are. A few KiB can declare thousands of
//! chunks of a hundred million pixels each, all naming one compressed stream, under a window of
//! a few pixels. Every limit of [`Limits`] is on one chunk; the meter is on their sum.
//!
//! What a read may cost depends on the window the caller asked for and on [`Limits`], and on no
//! number the file declares. The meter refuses; it never waits.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use crate::core::{
    error::{Limit, Result, exceeded},
    geom::{Rect, Size},
    limits::Limits,
    source::{Codec, FrameRule},
};

/// The pixels a read may hold at once and decode in all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Budget {
    pub(super) work: u64,
    pub(super) held: u64,
}

/// The kinds of reads, by how much they may decode for a pixel they return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadKind {
    /// Of chunks the level stores or computes from its own.
    Plain,
    /// Of a level that rebuilds the chunks it does not store from a finer level, which may miss
    /// them too.
    Rebuild,
    /// Of a level added after the open: a small level of a slide without a pyramid is composed
    /// from all of its level 0.
    Composed,
    /// Of an associated image, one chunk at a time.
    Whole,
}

/// Chunks held at once, in [`Limits::decode_pixels`] and in pixels of the window. A band holds
/// the chunks its window meets: neighbouring placed tiles overlap by a tenth of their side, and
/// the chunks along the edges of a window are held whole.
const HELD: u64 = 4;

/// Pixels a plain read decodes, in [`Limits::decode_pixels`] and in pixels of the window. A
/// strip as wide as the slide is decoded whole for the part of it under the window.
const PLAIN: (u64, u64) = (32, 64);

/// Pixels decoded and painted to rebuild chunks, in [`Limits::decode_pixels`]: 2^36 by default,
/// twice the whole level 0 of a large slide.
const REBUILD: u64 = 512;

/// The same for a composed level: 2^38 by default, each pixel of a level 0 of 2^36 painted in
/// up to four windows.
const COMPOSED: u64 = 2048;

impl Budget {
    /// What a read of `window` at 1/2^`reduce` may cost.
    pub(super) fn of(kind: ReadKind, limits: &Limits, window: Size, reduce: u8) -> Budget {
        // a limit lowered for the size of one chunk does not lower the sums below a real read's
        let chunk = limits.decode_pixels.max(Limits::DEFAULT.decode_pixels);
        let asked = window.pixels();
        let full = asked.saturating_mul(1 << (2 * u32::from(reduce.min(8))));
        let held = HELD
            .saturating_mul(chunk)
            .saturating_add(HELD.saturating_mul(asked));
        let (base, per_pixel) = match kind {
            ReadKind::Plain => (PLAIN.0.saturating_mul(chunk), PLAIN.1),
            ReadKind::Rebuild => (REBUILD.saturating_mul(limits.decode_pixels), PLAIN.1),
            ReadKind::Composed => (COMPOSED.saturating_mul(limits.decode_pixels), PLAIN.1),
            ReadKind::Whole => (HELD.saturating_mul(chunk), HELD),
        };
        Budget {
            work: base.saturating_add(per_pixel.saturating_mul(full)),
            held,
        }
    }
}

/// The meter of one read, shared by its bands, the reads nested in it and its producer.
#[derive(Debug)]
pub(super) struct Meter {
    budget: Budget,
    work: AtomicU64,
    held: AtomicU64,
    refused: AtomicBool,
}

impl Meter {
    pub(super) fn new(budget: Budget) -> Arc<Meter> {
        Arc::new(Meter {
            budget,
            work: AtomicU64::new(0),
            held: AtomicU64::new(0),
            refused: AtomicBool::new(false),
        })
    }

    fn refuse(&self, value: u64, most: u64) -> Result<()> {
        self.refused.store(true, Ordering::Relaxed);
        Err(exceeded(Limit::DecodePixels, value, most))
    }

    /// Counts `pixels` more to decode or paint.
    ///
    /// # Errors
    ///
    /// The read has none left.
    pub(super) fn work(&self, pixels: u64) -> Result<()> {
        // each addition is far below 2^64, and the first past the budget ends the read
        let sum = self
            .work
            .fetch_add(pixels, Ordering::Relaxed)
            .saturating_add(pixels);
        if sum > self.budget.work {
            return self.refuse(sum, self.budget.work);
        }
        Ok(())
    }

    /// The pixels counted so far, for [`Meter::back_to`].
    pub(super) fn counted(&self) -> u64 {
        self.work.load(Ordering::Relaxed)
    }

    /// Uncounts what was counted since `mark`: the read gave up those chunks, and another
    /// producer counts them again for it. Called while nothing else of the read runs.
    pub(super) fn back_to(&self, mark: u64) {
        self.work.store(mark, Ordering::Relaxed);
    }

    /// The meter refused something: the error the read ends with is its own, and says nothing of
    /// the chunks it claimed.
    pub(super) fn refused(&self) -> bool {
        self.refused.load(Ordering::Relaxed)
    }
}

/// Pixels a read holds, given back when this is dropped with the chunks it counts.
#[derive(Default)]
pub(super) struct Hold(Option<(Arc<Meter>, u64)>);

impl Hold {
    /// `pixels` held from now on.
    ///
    /// # Errors
    ///
    /// The read holds all it may.
    pub(super) fn of(meter: &Arc<Meter>, pixels: u64) -> Result<Hold> {
        let mut hold = Hold::default();
        hold.add(meter, pixels)?;
        Ok(hold)
    }

    /// Counts what `other`, of the same read, counts, and holds it with the rest.
    pub(super) fn join(&mut self, mut other: Hold) {
        match (&mut self.0, other.0.take()) {
            (Some((_, held)), Some((_, more))) => *held = held.saturating_add(more),
            (held @ None, more) => *held = more,
            (Some(_), None) => {}
        }
    }

    /// Counts `pixels` more held.
    ///
    /// # Errors
    ///
    /// The read holds all it may.
    pub(super) fn add(&mut self, meter: &Arc<Meter>, pixels: u64) -> Result<()> {
        let (meter, held) = self.0.get_or_insert_with(|| (Arc::clone(meter), 0));
        *held = held.saturating_add(pixels);
        let sum = meter
            .held
            .fetch_add(pixels, Ordering::Relaxed)
            .saturating_add(pixels);
        if sum > meter.budget.held {
            return meter.refuse(sum, meter.budget.held);
        }
        Ok(())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some((meter, held)) = &self.0 {
            meter.held.fetch_sub(*held, Ordering::Relaxed);
        }
    }
}

/// Shows that a chunk or a piece was counted. Only this module makes one: a chunk without one is not
/// decoded ([`At::Fetched`](super::unit::At)), and a piece without one gets no inputs
/// ([`Piece::list`](super::unit::Piece::list)).
pub(super) struct Paid(());

/// Counts one piece of `size` before its inputs are claimed: what is painted, and held as the
/// read's output.
///
/// # Errors
///
/// The read may not paint or hold it.
pub(super) fn charge_piece(meter: &Arc<Meter>, hold: &mut Hold, size: Size) -> Result<Paid> {
    meter.work(size.pixels())?;
    hold.add(meter, size.pixels())?;
    Ok(Paid(()))
}

/// Counts one chunk before its bytes are read: the pixels its stream may produce, which can be
/// more than its place shows, and what of them the read holds.
///
/// # Errors
///
/// The read may not decode or hold it.
pub(super) fn charge(
    meter: &Arc<Meter>,
    hold: &mut Hold,
    limits: &Limits,
    codec: &Codec,
    chunk: (Size, Option<Rect>, u8),
) -> Result<Paid> {
    meter.work(frame_most(codec, chunk.0, limits))?;
    hold.add(meter, held(limits, codec, chunk))?;
    Ok(Paid(()))
}

/// The pixels a read holds for one chunk, or for the part of it that it decodes: its size, that
/// part, and the shift it is reduced by.
pub(super) fn held(limits: &Limits, codec: &Codec, chunk: (Size, Option<Rect>, u8)) -> u64 {
    let (size, part, reduce) = chunk;
    let frame = frame_most(codec, size, limits);
    match (part, codec) {
        (Some(part), _) => part.size().pixels(),
        (None, Codec::RestartJpeg(jpeg)) => frame >> (2 * u32::from(jpeg.shift.min(8))),
        (None, Codec::Custom(decoder)) => frame.saturating_mul(decoder.held_per_pixel()),
        (None, _) => frame >> (2 * u32::from(reduce.min(8))),
    }
}

/// The most pixels the stream of a chunk of `size` may declare without being refused.
pub(super) fn frame_most(codec: &Codec, size: Size, limits: &Limits) -> u64 {
    match codec {
        Codec::Jpeg { frame, .. } | Codec::JpegDeep { frame, .. } | Codec::J2k { frame, .. } => {
            match frame {
                // a single strip may be declared 2^32 rows high; the decoder stops at its limit
                FrameRule::Within(nominal) => nominal
                    .pixels()
                    .min(limits.decode_pixels)
                    .max(size.pixels()),
                FrameRule::Exact | FrameRule::AtMost => size.pixels(),
            }
        }
        Codec::Items(inner) | Codec::Planes(inner) => frame_most(inner, size, limits),
        _ => size.pixels(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter(work: u64, held: u64) -> Arc<Meter> {
        Meter::new(Budget { work, held })
    }

    #[test]
    fn work_adds_up_and_what_is_held_is_given_back() {
        let m = meter(100, 60);
        for _ in 0..2 {
            let mut hold = Hold::default();
            hold.add(&m, 30).unwrap();
            hold.add(&m, 30).unwrap();
            m.work(50).unwrap();
        }
        assert!(!m.refused());
        assert!(m.work(1).is_err());
        assert!(m.refused());
        let mut hold = Hold::default();
        assert!(hold.add(&m, 61).is_err());
        drop(hold);
        assert_eq!(m.held.load(Ordering::Relaxed), 0);
    }

    /// Chunks given up and made again by another producer count once.
    #[test]
    fn what_a_read_gives_up_is_uncounted() {
        let m = meter(100, 60);
        m.work(40).unwrap();
        let mark = m.counted();
        m.work(60).unwrap();
        m.back_to(mark);
        m.work(60).unwrap();
        assert!(m.work(1).is_err());
    }

    /// The same window gives the same budget, whatever the chunks of the level are.
    #[test]
    fn a_budget_follows_the_window_alone() {
        let tile = Size { w: 512, h: 512 };
        let b = Budget::of(ReadKind::Plain, &Limits::DEFAULT, tile, 0);
        assert_eq!(b.held, (4 << 27) + (4 << 18));
        assert_eq!(b.work, (32 << 27) + (64 << 18));
        let reduced = Budget::of(ReadKind::Plain, &Limits::DEFAULT, tile, 1);
        assert_eq!(reduced.held, b.held);
        assert_eq!(reduced.work, (32 << 27) + (64 << 20));
    }

    #[test]
    fn a_strip_of_endless_rows_counts_as_the_largest_frame() {
        let codec = Codec::J2k {
            color: crate::core::source::J2kColor::Rgb,
            frame: FrameRule::Within(Size {
                w: 1000,
                h: u32::MAX,
            }),
        };
        let size = Size { w: 1000, h: 10 };
        assert_eq!(frame_most(&codec, size, &Limits::DEFAULT), 1 << 27);
    }
}
