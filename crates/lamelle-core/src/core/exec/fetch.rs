//! The bytes of a read's stored chunks: one request per blob, whoever the chunks are for.

use std::{collections::VecDeque, ops::Range};

use bytes::Bytes;
use futures_util::future::join_all;

use super::{
    meter::{Hold, Paid, charge},
    produce::Read,
    unit::{At, Make, PieceInput, Place, Step, Stored, stored_at},
};
use crate::core::{
    cursor::saturating_usize,
    error::{CorruptKind, Error, Result, corrupt},
    io::{Advice, Blob, read_many},
};

/// The bytes one blob is asked for in one batch from which its ranges are looked over for those
/// it would give several times: a read of a few chunks asks for less and pays nothing.
const SHARED_FROM: u64 = 16 << 20;

/// How many times over the ranges of such a batch may cover the bytes they name, identical ranges
/// counted once. The chunks of a file do not overlap, or by the few bytes a writer rounds up; a
/// source that copies (a store, a file not mapped) allocates each range it is asked for.
const OVERLAP: u64 = 4;

/// The ranges one blob is asked for.
struct Ask {
    blob: u32,
    ranges: Vec<Range<u64>>,
    /// Where each range wanted is in the request, when some were wanted twice; empty when the
    /// request is what was wanted.
    places: Vec<usize>,
}

impl Ask {
    /// Asks once for each range of a large batch: chunks may name the same bytes (one blank tile
    /// stored once).
    fn share(&mut self) -> Result<()> {
        if self.ranges.len() < 2 || bytes(&self.ranges) <= SHARED_FROM {
            return Ok(());
        }
        let ranges = &self.ranges;
        let mut order: Vec<usize> = (0..ranges.len()).collect();
        order.sort_unstable_by_key(|&i| (ranges[i].start, ranges[i].end));
        let mut once: Vec<Range<u64>> = Vec::new();
        let mut places = vec![0; ranges.len()];
        // the bytes named, each counted once, and the end of those counted
        let (mut named, mut upto) = (0u64, 0u64);
        for i in order {
            let r = &ranges[i];
            if once.last() != Some(r) {
                named += r.end.saturating_sub(upto.max(r.start));
                upto = upto.max(r.end);
                once.push(r.clone());
            }
            places[i] = once.len() - 1;
        }
        let asked = bytes(&once);
        if asked > named.saturating_mul(OVERLAP) {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                format!(
                    "chunks of a read ask blob {} for {asked} bytes in ranges that overlap, of \
                     {named} bytes",
                    self.blob
                ),
            ));
        }
        if once.len() < ranges.len() {
            self.ranges = once;
            self.places = places;
        }
        Ok(())
    }
}

fn bytes(ranges: &[Range<u64>]) -> u64 {
    ranges.iter().fold(0, |sum, r| {
        sum.saturating_add(r.end.saturating_sub(r.start))
    })
}

/// A chunk whose ranges are `first..first + n` of an [`Ask`].
struct Want {
    place: Place,
    ask: usize,
    first: usize,
    n: usize,
    paid: Paid,
}

impl Read<'_> {
    /// The bytes of `ranges`. Its files are told whether the windows of a slide's scans are prepared.
    async fn bytes_of(&self, blob: &dyn Blob, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        let slide = self.job.slide;
        if !slide.blocking_io && slide.ahead.prepares() {
            // what is claimed already may have a read waiting for it
            if self.claims_late {
                return blob.get_spare(ranges, self.access).await;
            }
            blob.advise(Advice::Led {
                on: slide.ahead.leads(),
                // one core also receives what is read ahead for nothing
                alone: self.core.pool().threads() == 1 || slide.ahead.is_far(),
            });
        }
        read_many(blob, ranges, self.access).await
    }

    /// Reads the bytes of every located chunk this read makes. Each chunk is counted first: a
    /// read past what it may decode or hold asks for nothing.
    ///
    /// A chunk another read makes is left alone: reading it would decode it too. A chunk of no
    /// ranges (an iSyntax tile without codeblocks) goes on with no bytes, else its claim would
    /// never end.
    ///
    /// `waiting`: what the read waits for, given up when its caller is gone.
    pub(super) async fn fetch(
        &self,
        steps: &mut [Step],
        waiting: &mut VecDeque<Step>,
        held: &mut Hold,
    ) -> Result<bool> {
        let mut wants: Vec<Want> = Vec::new();
        // a read names one blob or a few
        let mut asks: Vec<Ask> = Vec::new();
        let mut want = |place: Place, stored: &Stored, hold: &mut Hold| -> Result<()> {
            let At::Located { loc, .. } = &stored.at else {
                return Ok(());
            };
            if !stored.flight.ours() {
                return Ok(());
            }
            let codec = self.codec(stored.level, loc.codec)?;
            let paid = charge(
                &self.meter,
                hold,
                self.limits(),
                codec,
                (loc.size, stored.part, stored.reduce),
            )?;
            let ask = match asks.iter().position(|a| a.blob == loc.blob.0) {
                Some(ask) => ask,
                None => {
                    asks.push(Ask {
                        blob: loc.blob.0,
                        ranges: Vec::new(),
                        places: Vec::new(),
                    });
                    asks.len() - 1
                }
            };
            let first = asks[ask].ranges.len();
            asks[ask].ranges.extend(loc.ranges.iter().cloned());
            wants.push(Want {
                place,
                ask,
                first,
                n: loc.ranges.len(),
                paid,
            });
            Ok(())
        };
        for (step, one) in steps.iter_mut().enumerate() {
            match &mut one.make {
                Make::Stored(stored) => want(Place { step, input: None }, stored, held)?,
                Make::Piece(piece) => {
                    let (inputs, hold) = piece.inputs_mut();
                    for (i, input) in inputs.iter().enumerate() {
                        if let PieceInput::Stored(stored) = input {
                            let input = Some(i);
                            want(Place { step, input }, stored, hold)?;
                        }
                    }
                }
            }
        }
        if wants.is_empty() {
            return Ok(false);
        }
        let mut blobs = Vec::with_capacity(asks.len());
        for ask in &mut asks {
            ask.share()?;
            let blob = self.blobs().get(saturating_usize(u64::from(ask.blob)));
            blobs.push(blob.ok_or_else(|| {
                corrupt(
                    CorruptKind::OutOfRange,
                    format!("blob {} is not one of this slide's blobs", ask.blob),
                )
            })?);
        }
        // all in the air together: a read over several data files (MIRAX) waits for the slowest,
        // not for their sum
        let replies = join_all(
            asks.iter()
                .zip(&blobs)
                .map(|(ask, blob)| self.bytes_of(blob.as_ref(), &ask.ranges)),
        );
        // given up, the requests not sent yet leave the queue, and those on their way are dropped
        let replies = self.unless_gone(steps, waiting, replies).await;
        let replies = replies.ok_or(Error::Cancelled)?;
        let mut got = Vec::with_capacity(replies.len());
        for reply in replies {
            got.push(reply?);
        }
        for want in wants {
            let (ask, got) = (&asks[want.ask], &got[want.ask]);
            let mut parts = Vec::with_capacity(want.n);
            for i in want.first..want.first + want.n {
                let i = ask.places.get(i).copied().unwrap_or(i);
                parts.push(got.get(i).cloned().ok_or_else(|| {
                    corrupt(
                        CorruptKind::Inconsistent,
                        "a chunk range was fetched and then missing",
                    )
                })?);
            }
            if let Some(stored) = stored_at(steps, want.place)
                && let At::Located { loc, heavy } = &stored.at
            {
                stored.at = At::Fetched {
                    codec: loc.codec,
                    size: loc.size,
                    heavy: *heavy,
                    parts,
                    paid: want.paid,
                };
            }
        }
        Ok(true)
    }
}
