//! A chunk a read makes, from its claim to its pixels.

use std::sync::Arc;

use bytes::Bytes;

use super::meter::Hold;
use crate::core::{
    cache::{Claim, Waiter},
    chunk::{Chunk, ChunkKey},
    error::{Error, Result},
    geom::Rect,
    plan::Resolved,
    source::{CacheClass, Loc, Synthesize},
};

pub(super) struct Item {
    pub(super) step: u32,
    pub(super) from_waiter: bool,
    pub(super) retries: u8,
    pub(super) decode_started: bool,
    pub(super) hold: Option<Claim>,
    pub(super) ready: Option<Arc<Chunk>>,
    pub(super) stored: Option<St>,
    pub(super) derived: Option<Dv>,
    /// Only this part of the stored chunk is decoded, in its pixels at the read's resolution
    /// ([`part_boxes`]): no claim, nothing cached.
    pub(super) part: Option<Rect>,
}

pub(super) struct St {
    pub(super) index: u64,
    pub(super) loc: Option<Loc>,
    pub(super) heavy: bool,
    pub(super) parts: Option<Vec<Bytes>>,
}

pub(super) struct Dv {
    pub(super) piece: Rect,
    pub(super) synth: Arc<dyn Synthesize>,
    pub(super) inputs: Option<Vec<Inp>>,
    /// The piece stands for a stored chunk of a read at 1/2^`shrink` (a rebuilt tile): it is
    /// derived at full size and shrunk by the box mean before it is published under the stored
    /// chunk's key. 0: published as composed.
    pub(super) shrink: u8,
    /// Its inputs, given back once it is composed.
    pub(super) hold: Hold,
}

pub(super) struct Inp {
    pub(super) spec: InpSpec,
    /// A reduced nested read the level refused: `ready` is absent, and a fallback input after
    /// it is read.
    pub(super) refused: bool,
    pub(super) hold: Option<Claim>,
    pub(super) waiter: Option<Waiter>,
    pub(super) loc: Option<Loc>,
    pub(super) heavy: bool,
    pub(super) parts: Option<Vec<Bytes>>,
    pub(super) ready: Option<Arc<Chunk>>,
    pub(super) decode_started: bool,
    pub(super) key: ChunkKey,
    pub(super) retries: u8,
}

pub(super) enum InpSpec {
    Stored {
        index: u64,
    },
    Read {
        level: u16,
        rect: Rect,
        alpha: bool,
        reduce: u8,
        fallback: bool,
    },
}

pub(super) struct Pending {
    pub(super) step: u32,
    pub(super) key: ChunkKey,
    pub(super) class: CacheClass,
    pub(super) waiter: Option<Waiter>,
    pub(super) from_waiter: bool,
    pub(super) retries: u8,
    /// The part of the chunk the read decodes when no other read is decoding the whole of it.
    pub(super) part: Option<Rect>,
    /// Where a stored chunk is, located with those the read decodes
    /// ([`locate`](super::produce::locate)).
    pub(super) found: Option<Resolved>,
    /// What counts the chunk's pixels, from before this read decodes any.
    pub(super) hold: Option<Hold>,
}

pub(super) fn fresh_stored(step: u32, index: u64, hold: Option<Claim>) -> Item {
    Item {
        step,
        from_waiter: false,
        retries: 0,
        decode_started: false,
        hold,
        ready: None,
        stored: Some(St {
            index,
            loc: None,
            heavy: false,
            parts: None,
        }),
        derived: None,
        part: None,
    }
}

pub(super) fn fresh_derived(
    step: u32,
    piece: Rect,
    synth: Arc<dyn Synthesize>,
    hold: Option<Claim>,
) -> Item {
    Item {
        step,
        from_waiter: false,
        retries: 0,
        decode_started: false,
        hold,
        ready: None,
        stored: None,
        derived: Some(Dv {
            piece,
            synth,
            inputs: None,
            shrink: 0,
            hold: Hold::default(),
        }),
        part: None,
    }
}

pub(super) fn publish_absent(item: &mut Item) -> Result<()> {
    if let Some(claim) = item.hold.take() {
        match claim.publish(Ok(Chunk::Absent)) {
            Ok(c) => item.ready = Some(c),
            Err(e) => return Err(arc_err(e)),
        }
    } else {
        item.ready = Some(Arc::new(Chunk::Absent));
    }
    Ok(())
}

pub(super) fn arc_err(arc: Arc<Error>) -> Error {
    match Arc::try_unwrap(arc) {
        Ok(err) => err,
        Err(err) => Error::Shared(err),
    }
}

pub(super) fn publish_held(
    hold: &mut Option<Claim>,
    result: std::result::Result<Chunk, Error>,
) -> Result<Arc<Chunk>> {
    if let Some(claim) = hold.take() {
        claim.publish(result).map_err(arc_err)
    } else {
        result.and_then(Chunk::checked).map(Arc::new)
    }
}

pub(super) fn listeners(item: &Item) -> usize {
    item.hold.as_ref().map(Claim::listeners).unwrap_or(0)
}
