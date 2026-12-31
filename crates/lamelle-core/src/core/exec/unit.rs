//! A chunk a read makes, from its claim to its pixels.
//!
//! [`Flight`] is who makes the chunk: this read under a claim, this read alone, or another read.
//! [`Stored`] and [`Piece`] are what is made. A stored chunk is the same type whether a step of
//! the plan names it or a piece is composed from it.

use std::{sync::Arc, task::Waker};

use bytes::Bytes;

use super::meter::{Hold, Paid};
use crate::core::{
    cache::{Claim, Claimed, Outcome, Waiter},
    chunk::{Chunk, ChunkKey},
    error::{Error, Result},
    geom::{Rect, Size},
    owner::Core,
    source::{CacheClass, Loc, Synthesize},
};

/// How many times a chunk another read failed to make is claimed again.
const RETRIES: u8 = 2;

/// Who makes a chunk.
enum State {
    /// Another read.
    Theirs(Waiter),
    /// This read. Its waiters are told when the claim is published or dropped.
    Mine(Claim),
    /// This read, for itself: the chunk is not cached, or its claim is over.
    Alone,
    Done(Arc<Chunk>),
}

/// The claim side of a chunk. A read that waits for a chunk holds no claim on it.
pub(super) struct Flight {
    /// Where the chunk is cached; `None` when it is not.
    key: Option<(CacheClass, ChunkKey)>,
    retries: u8,
    /// Another read had the chunk first.
    waited: bool,
    state: State,
}

impl Flight {
    /// A chunk made by this read alone. With a key, it can still be claimed
    /// ([`Flight::claim_late`]).
    pub(super) fn alone(key: Option<(CacheClass, ChunkKey)>) -> Flight {
        Flight {
            key,
            retries: 0,
            waited: false,
            state: State::Alone,
        }
    }

    /// The chunk from the cache, or a claim on it, or a wait for the read that has it.
    pub(super) fn claim(core: &Core, class: CacheClass, key: ChunkKey) -> Flight {
        Flight {
            key: Some((class, key)),
            retries: 0,
            waited: false,
            state: claim_state(core, class, key),
        }
    }

    /// Claims a chunk this read makes alone. When another read is making it, this one goes on
    /// alone.
    pub(super) fn claim_late(&mut self, core: &Core) {
        if let (State::Alone, Some((class, key))) = (&self.state, self.key) {
            match claim_state(core, class, key) {
                State::Theirs(_) => {}
                state => self.state = state,
            }
        }
    }

    /// Where the chunk is cached, or will be once it is claimed.
    pub(super) fn key(&self) -> Option<ChunkKey> {
        self.key.map(|(_, key)| key)
    }

    /// The flight, taken for another way to make the same chunk.
    pub(super) fn take(&mut self) -> Flight {
        std::mem::replace(self, Flight::alone(None))
    }

    /// This read makes the chunk and has not finished.
    pub(super) fn ours(&self) -> bool {
        matches!(self.state, State::Mine(_) | State::Alone)
    }

    pub(super) fn waiting(&self) -> bool {
        matches!(self.state, State::Theirs(_))
    }

    pub(super) fn done(&self) -> Option<&Arc<Chunk>> {
        match &self.state {
            State::Done(chunk) => Some(chunk),
            _ => None,
        }
    }

    pub(super) fn take_done(&mut self) -> Option<Arc<Chunk>> {
        match std::mem::replace(&mut self.state, State::Alone) {
            State::Done(chunk) => Some(chunk),
            state => {
                self.state = state;
                None
            }
        }
    }

    /// Another read had the chunk first: when a chunk of the window then fails, its error is
    /// shared, whichever read met it.
    pub(super) fn waited(&self) -> bool {
        self.waited
    }

    /// The waiter of a chunk another read makes. Its outcome is given to [`Flight::settle`].
    pub(super) fn take_waiter(&mut self) -> Option<Waiter> {
        match std::mem::replace(&mut self.state, State::Alone) {
            State::Theirs(waiter) => Some(waiter),
            state => {
                self.state = state;
                None
            }
        }
    }

    /// The outcome of a wait. A chunk its owner failed is claimed again, [`RETRIES`] times at
    /// most. One its owner gave up (dropped, or panicking) is claimed again without counting:
    /// this read makes it at worst.
    ///
    /// # Errors
    ///
    /// The owners' last error.
    pub(super) fn settle(&mut self, core: &Core, outcome: Outcome) -> Result<()> {
        self.waited = true;
        match outcome {
            Outcome::Ready(chunk) => {
                self.state = State::Done(chunk);
                return Ok(());
            }
            Outcome::Failed(err) => {
                if self.retries >= RETRIES {
                    return Err(Error::Shared(err));
                }
                self.retries += 1;
            }
            Outcome::Abandoned => {}
        }
        if let Some((class, key)) = self.key {
            self.state = claim_state(core, class, key);
        }
        Ok(())
    }

    /// Gives the claim up, if there is one: the read makes the chunk for itself.
    pub(super) fn unclaim(&mut self) {
        if self.claimed() {
            self.state = State::Alone;
        }
    }

    /// Ends the chunk: its waiters get `result`, and this read its chunk or the error.
    ///
    /// # Errors
    ///
    /// That of `result`, or the chunk does not hold what it declares.
    pub(super) fn publish(&mut self, result: Result<Chunk>) -> Result<()> {
        let made = match std::mem::replace(&mut self.state, State::Alone) {
            State::Mine(claim) => claim.publish(result).map_err(unshared),
            _ => result.and_then(Chunk::checked).map(Arc::new),
        };
        self.state = State::Done(made?);
        Ok(())
    }

    /// Ends the claim, if there is one, with `err`, and gives the error back for the read.
    pub(super) fn fail(&mut self, err: Error) -> Error {
        if !matches!(self.state, State::Mine(_)) {
            return err;
        }
        let err = Arc::new(err);
        self.fail_with(&err);
        unshared(err)
    }

    pub(super) fn fail_with(&mut self, err: &Arc<Error>) {
        if matches!(self.state, State::Mine(_)) {
            let _ = self.publish(Err(Error::Shared(Arc::clone(err))));
        }
    }

    pub(super) fn claimed(&self) -> bool {
        matches!(self.state, State::Mine(_))
    }

    /// Whether another read waits for this one to make the chunk. `waker` is then woken once none does.
    pub(super) fn awaited(&self, waker: &Waker) -> bool {
        matches!(&self.state, State::Mine(claim) if claim.awaited(waker))
    }

    /// The reads waiting for this one to make the chunk.
    pub(super) fn listeners(&self) -> usize {
        match &self.state {
            State::Mine(claim) => claim.listeners(),
            _ => 0,
        }
    }
}

fn claim_state(core: &Core, class: CacheClass, key: ChunkKey) -> State {
    match core.cache(class).claim(key) {
        Claimed::Hit(chunk) => State::Done(chunk),
        Claimed::Mine(claim) => State::Mine(claim),
        Claimed::Theirs(waiter) => State::Theirs(waiter),
    }
}

/// `err`, as every read that needed the chunk is told it.
pub(super) fn shared(err: Error) -> Error {
    match err {
        Error::Shared(_) => err,
        err => Error::Shared(Arc::new(err)),
    }
}

pub(super) fn unshared(err: Arc<Error>) -> Error {
    Arc::try_unwrap(err).unwrap_or_else(Error::Shared)
}

/// How far a stored chunk is.
pub(super) enum At {
    /// Its place in the file is not known.
    Unknown,
    Located {
        loc: Loc,
        heavy: bool,
    },
    /// The level does not store it.
    Missing,
    Fetched {
        codec: u16,
        size: Size,
        heavy: bool,
        /// One per range: a chunk of no ranges has none, and is decoded as any other.
        parts: Vec<Bytes>,
        paid: Paid,
    },
    /// Given to the decoder: its flight holds the outcome.
    Decoded,
}

/// A chunk the file stores.
pub(super) struct Stored {
    pub(super) flight: Flight,
    pub(super) level: u16,
    pub(super) index: u64,
    pub(super) reduce: u8,
    /// Only this rectangle is decoded, in the chunk's pixels at the read's resolution. It is
    /// not claimed and not cached.
    pub(super) part: Option<Rect>,
    pub(super) at: At,
}

/// Pixels read from another level into a window of their own.
pub(super) struct Nested {
    pub(super) level: u16,
    pub(super) rect: Rect,
    pub(super) alpha: bool,
    pub(super) reduce: u8,
    pub(super) fallback: bool,
    pub(super) got: NestedGot,
}

pub(super) enum NestedGot {
    Todo,
    /// The level refused the reduced read: the input is absent, and a fallback after it is read.
    Refused(Arc<Chunk>),
    /// A fallback nothing asks for: the input is absent.
    Skipped(Arc<Chunk>),
    /// The window, held until the piece is composed.
    Done(Arc<Chunk>, Hold),
}

pub(super) enum PieceInput {
    Stored(Stored),
    Nested(Nested),
}

impl PieceInput {
    pub(super) fn done(&self) -> Option<&Arc<Chunk>> {
        match self {
            PieceInput::Stored(stored) => stored.flight.done(),
            PieceInput::Nested(nested) => match &nested.got {
                NestedGot::Todo => None,
                NestedGot::Refused(chunk)
                | NestedGot::Skipped(chunk)
                | NestedGot::Done(chunk, _) => Some(chunk),
            },
        }
    }
}

/// A chunk composed from others.
pub(super) struct Piece {
    pub(super) flight: Flight,
    pub(super) rect: Rect,
    pub(super) synth: Arc<dyn Synthesize>,
    /// `None` until the tables that list them are read ([`Piece::list`]).
    inputs: Option<Vec<PieceInput>>,
    /// The piece stands for a stored chunk of a read at 1/2^`shrink`: it is composed at full
    /// size, then shrunk by the box mean. 0: published as composed.
    pub(super) shrink: u8,
    /// The pixels of its stored inputs, held until it is composed.
    hold: Hold,
}

impl Piece {
    pub(super) fn new(flight: Flight, rect: Rect, synth: Arc<dyn Synthesize>, shrink: u8) -> Piece {
        Piece {
            flight,
            rect,
            synth,
            inputs: None,
            shrink,
            hold: Hold::default(),
        }
    }

    /// Whether its inputs are known.
    pub(super) fn listed(&self) -> bool {
        self.inputs.is_some()
    }

    /// Gives the piece, counted (`_paid`), its inputs.
    pub(super) fn list(&mut self, inputs: Vec<PieceInput>, _paid: Paid) {
        self.inputs = Some(inputs);
    }

    /// Its inputs, none before they are known.
    pub(super) fn inputs(&self) -> &[PieceInput] {
        self.inputs.as_deref().unwrap_or_default()
    }

    /// Its inputs, and what counts the pixels of those stored.
    pub(super) fn inputs_mut(&mut self) -> (&mut [PieceInput], &mut Hold) {
        (
            self.inputs.as_deref_mut().unwrap_or_default(),
            &mut self.hold,
        )
    }

    /// Its inputs the file stores.
    pub(super) fn stored_inputs_mut(&mut self) -> impl Iterator<Item = &mut Stored> {
        let inputs = self.inputs.iter_mut().flatten();
        inputs.filter_map(|input| match input {
            PieceInput::Stored(stored) => Some(stored),
            PieceInput::Nested(_) => None,
        })
    }

    /// Drops its inputs: the piece is composed, and they were held for it alone.
    pub(super) fn composed(&mut self) {
        self.inputs = Some(Vec::new());
        self.hold = Hold::default();
    }
}

pub(super) enum Make {
    Stored(Stored),
    Piece(Piece),
}

/// One step of the plan the cache did not hold.
pub(super) struct Step {
    pub(super) step: u32,
    pub(super) make: Make,
    /// What counts the pixels of a chunk another read makes, from before this read decodes any.
    pub(super) awaited: Option<Hold>,
}

impl Step {
    /// It is a chunk the file stores, as far as is known.
    pub(super) fn is_stored(&self) -> bool {
        matches!(self.make, Make::Stored(_))
    }

    pub(super) fn flight(&self) -> &Flight {
        match &self.make {
            Make::Stored(stored) => &stored.flight,
            Make::Piece(piece) => &piece.flight,
        }
    }

    pub(super) fn flight_mut(&mut self) -> &mut Flight {
        match &mut self.make {
            Make::Stored(stored) => &mut stored.flight,
            Make::Piece(piece) => &mut piece.flight,
        }
    }

    /// The inputs of a piece that has them.
    pub(super) fn inputs(&self) -> &[PieceInput] {
        match &self.make {
            Make::Piece(piece) => piece.inputs(),
            Make::Stored(_) => &[],
        }
    }

    pub(super) fn inputs_mut(&mut self) -> &mut [PieceInput] {
        match &mut self.make {
            Make::Piece(piece) => piece.inputs_mut().0,
            Make::Stored(_) => &mut [],
        }
    }
}

/// Where a stored chunk is among a read's steps: a step, or an input of one.
#[derive(Clone, Copy)]
pub(super) struct Place {
    pub(super) step: usize,
    pub(super) input: Option<usize>,
}

/// Every stored chunk of `steps`: the steps, and the inputs of the pieces.
pub(super) fn stored_mut(steps: &mut [Step]) -> impl Iterator<Item = (Place, &mut Stored)> {
    steps.iter_mut().enumerate().flat_map(|(step, one)| {
        let (stored, inputs) = match &mut one.make {
            Make::Stored(stored) => (Some(stored), None),
            Make::Piece(piece) => (None, piece.inputs.as_mut()),
        };
        let stored = stored.map(|s| (Place { step, input: None }, s));
        let inputs = inputs
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(move |(i, input)| match input {
                PieceInput::Stored(s) => Some((
                    Place {
                        step,
                        input: Some(i),
                    },
                    s,
                )),
                PieceInput::Nested(_) => None,
            });
        stored.into_iter().chain(inputs)
    })
}

/// The stored chunk at `place`.
pub(super) fn stored_at(steps: &mut [Step], place: Place) -> Option<&mut Stored> {
    match (&mut steps.get_mut(place.step)?.make, place.input) {
        (Make::Stored(stored), None) => Some(stored),
        (Make::Piece(piece), Some(i)) => match piece.inputs.as_mut()?.get_mut(i)? {
            PieceInput::Stored(stored) => Some(stored),
            PieceInput::Nested(_) => None,
        },
        _ => None,
    }
}
