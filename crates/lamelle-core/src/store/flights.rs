//! Fetches in the air: the bytes of an object version that a request is bringing in, shared by
//! every read that waits for them. A flight is polled by whoever waits for it; the table holds
//! it weakly, so a flight that nobody waits for any more is dropped. Its request is then never sent,
//! or ends by itself when it is short and quick ([`landing`]), or is cut.

use std::{
    collections::HashMap,
    ops::Range,
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_util::future::{Either, FutureExt, Shared, WeakShared, select};

use super::backend::FillBlocks;
use crate::core::{
    cursor::saturating_usize,
    error::{Error, StorageError},
    io::{BoxFut, MaybeSend},
    sync::lock,
};

/// Bytes on their way.
pub(super) type Flight = Shared<BoxFut<'static, Result<Bytes, Missed>>>;

/// A flight as the table holds it: there while somebody waits for it.
type Waited = WeakShared<BoxFut<'static, Result<Bytes, Missed>>>;

/// Why a flight brought no bytes.
#[derive(Clone, Debug)]
pub(super) enum Missed {
    /// Its request failed. The back-end has retried it already, so nobody who waited for the
    /// flight sends the request again: each gets this error.
    Failed(Arc<Error>),
    /// Its bytes are not there, and no request failed: they left the cache meanwhile. Whoever
    /// needs them asks for them.
    Absent,
}

/// The error of a failed request, for one of the reads that waited for it. A read that was
/// alone gets the error itself, the others a copy with the same class, location and message.
pub(super) fn error_of_one(e: Arc<Error>) -> Error {
    match Arc::try_unwrap(e) {
        Ok(e) => e,
        Err(e) => match &*e {
            Error::Storage(s) => {
                let copy = StorageError::of(s.class, &s.location);
                Error::Storage(match &s.source {
                    Some(source) => copy.with_source(source.to_string()),
                    None => copy,
                })
            }
            _ => Error::Shared(e),
        },
    }
}

/// One part of a request's bytes: cached, or on its way.
pub(super) type Part = Result<Bytes, Flight>;

/// What a flight brings: the id its bytes are cached under (a version of an object, and how
/// it is cut into blocks), and their range.
pub(super) type FlightKey = (u64, u64, u64);

/// The flights of one store.
pub(super) struct Flights {
    table: Mutex<InAir>,
}

/// The table of flights, locked.
pub(super) struct InAir {
    /// (the request that brings the bytes, the flight).
    map: HashMap<FlightKey, (u64, Waited)>,
    next: u64,
    /// The size of the table after it was last swept of the flights nobody waited for.
    swept: usize,
}

impl Flights {
    pub(super) fn new() -> Flights {
        Flights {
            table: Mutex::new(InAir {
                map: HashMap::new(),
                next: 0,
                swept: 0,
            }),
        }
    }

    /// The table. Nothing is awaited while it is held.
    pub(super) fn table(&self) -> MutexGuard<'_, InAir> {
        lock(&self.table)
    }

    /// The request `serial` is over: its flights leave the table.
    pub(super) fn landed(&self, serial: u64, keys: impl Iterator<Item = FlightKey>) {
        let mut air = lock(&self.table);
        for k in keys {
            if air.map.get(&k).is_some_and(|(s, _)| *s == serial) {
                air.map.remove(&k);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        lock(&self.table).map.len()
    }
}

impl InAir {
    /// The flight bringing `key`, when there is one and somebody still waits for it.
    pub(super) fn get(&self, key: &FlightKey) -> Option<Flight> {
        self.map.get(key)?.1.upgrade()
    }

    /// The number of a new request, for the flights it brings.
    pub(super) fn serial(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Records `flight`, which goes on without its first readers, unless another one brings `key`.
    pub(super) fn again(&mut self, key: FlightKey, serial: u64, flight: &Flight) {
        if self.get(&key).is_none() {
            self.insert(key, serial, flight);
        }
    }

    /// Records `flight` as bringing `key`, for the request `serial`. The caller keeps the
    /// flight: the table does not.
    pub(super) fn insert(&mut self, key: FlightKey, serial: u64, flight: &Flight) {
        // a flight already over has nothing to wait for
        let Some(weak) = flight.downgrade() else {
            return;
        };
        self.map.insert(key, (serial, weak));
        // flights given up before they landed stay as dead entries: swept when the table has
        // doubled, so that it never holds more than twice the flights in the air
        if self.map.len() >= (2 * self.swept).max(64) {
            self.map.retain(|_, (_, w)| w.upgrade().is_some());
            self.swept = self.map.len();
        }
    }
}

/// A new flight running `fut`.
pub(super) fn flight(
    fut: impl Future<Output = Result<Bytes, Missed>> + MaybeSend + 'static,
) -> Flight {
    let boxed: BoxFut<'static, Result<Bytes, Missed>> = Box::pin(fut);
    boxed.shared()
}

/// Most bytes of a request that ends without its readers. To cut a request closes its connection, and
/// a new one costs 20 to 30 ms on a near store, the time of 2 to 3 MiB on the old one. A request of
/// this length is given up half way on average, and has as much left.
const LANDS_BYTES: u64 = 4 << 20;

/// What a flight and its request say to each other: whether the request is sent and short enough to
/// end without its readers, and whether they are gone.
#[derive(Clone, Default)]
pub(crate) struct Lands(Arc<Landed>);

#[derive(Default)]
struct Landed {
    /// The client the request was sent to, when it may end without its readers.
    by: Mutex<Option<Arc<dyn FillBlocks>>>,
    given_up: AtomicBool,
}

impl Lands {
    /// The request is sent to `client`, for `bytes` bytes.
    pub(super) fn sent(&self, client: &Arc<dyn FillBlocks>, bytes: u64) {
        *lock(&self.0.by) = (bytes <= LANDS_BYTES).then(|| Arc::clone(client));
    }

    /// A flight whose readers are gone.
    #[cfg(test)]
    pub(crate) fn alone() -> Lands {
        let lands = Lands::default();
        lands.0.given_up.store(true, Ordering::Release);
        lands
    }

    /// The readers are gone: the request may end, and nothing more is sent.
    pub(crate) fn given_up(&self) -> bool {
        self.0.given_up.load(Ordering::Acquire)
    }
}

/// The request of a flight, and what it brings.
type Work<T> = BoxFut<'static, Result<T, Missed>>;

/// `work`, the request of a flight. Dropped before it ends, when nobody waits for it any more, it is
/// given to `keep` if `lands` says so. It then has [`FillBlocks::late`] to end. A reader that joins
/// it meanwhile gets its bytes, or [`Missed::Absent`] when it is late or fails: that reader sends a
/// request of its own.
pub(super) fn landing<T: MaybeSend + 'static>(
    work: Work<T>,
    lands: Lands,
    keep: impl FnOnce(Work<T>) + MaybeSend + Unpin + 'static,
) -> Work<T> {
    Box::pin(Landing {
        work: Some((work, keep)),
        lands,
    })
}

struct Landing<T: MaybeSend + 'static, K: FnOnce(Work<T>)> {
    /// Until it ends.
    work: Option<(Work<T>, K)>,
    lands: Lands,
}

impl<T: MaybeSend + 'static, K: FnOnce(Work<T>) + Unpin> Future for Landing<T, K> {
    type Output = Result<T, Missed>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some((work, _)) = &mut self.work else {
            return Poll::Pending;
        };
        let got = work.as_mut().poll(cx);
        if got.is_ready() {
            self.work = None;
        }
        got
    }
}

impl<T: MaybeSend + 'static, K: FnOnce(Work<T>)> Drop for Landing<T, K> {
    fn drop(&mut self) {
        let client = lock(&self.lands.0.by).take();
        if let (Some((work, keep)), Some(client)) = (self.work.take(), client) {
            self.lands.0.given_up.store(true, Ordering::Release);
            let late = client.late();
            keep(Box::pin(async move {
                match select(work, late).await {
                    Either::Left((Ok(got), _)) => Ok(got),
                    Either::Left((Err(_), _)) | Either::Right(_) => Err(Missed::Absent),
                }
            }));
        }
    }
}

/// The bytes of `r` from its chunks of `chunk` bytes. Chunks that do not hold all of `r` are
/// [`Missed::Absent`]; a chunk whose request failed gives its error.
pub(super) async fn assemble(
    r: &Range<u64>,
    chunk: u64,
    parts: Vec<Part>,
) -> Result<Bytes, Missed> {
    let base = r.start / chunk * chunk;
    if let [part] = parts.as_slice() {
        // one chunk: a slice of it
        let b = match part {
            Ok(b) => b.clone(),
            Err(f) => f.clone().await?,
        };
        let (a, z) = (
            saturating_usize(r.start - base),
            saturating_usize(r.end - base),
        );
        return if z <= b.len() {
            Ok(b.slice(a..z))
        } else {
            Err(Missed::Absent)
        };
    }
    let mut got = Vec::with_capacity(parts.len());
    for part in parts {
        got.push(match part {
            Ok(b) => b,
            Err(f) => f.await?,
        });
    }
    // past the address space (32-bit targets): no buffer holds it
    let len = usize::try_from(r.end - r.start).map_err(|_| Missed::Absent)?;
    let mut out = Vec::with_capacity(len);
    let mut pos = r.start;
    for (k, b) in got.iter().enumerate() {
        let start = base + k as u64 * chunk;
        // a short chunk before this one: bytes missing
        let a = pos.checked_sub(start).ok_or(Missed::Absent)?;
        let (a, z) = (
            saturating_usize(a),
            saturating_usize(r.end - start).min(b.len()),
        );
        if a > z {
            return Err(Missed::Absent);
        }
        out.extend_from_slice(&b[a..z]);
        pos = start + z as u64;
    }
    if pos == r.end {
        Ok(Bytes::from(out))
    } else {
        Err(Missed::Absent)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Waker},
    };

    use rstest::rstest;

    use super::*;
    use crate::core::{error::StorageClass, task::block_on};

    /// Chunk `k` of 10 bytes, holding bytes `10k..10k + len` (each byte its offset).
    fn part(k: u64, len: u64) -> Part {
        Ok((k * 10..k * 10 + len)
            .map(|i| i as u8)
            .collect::<Vec<u8>>()
            .into())
    }

    fn pending(b: Option<Bytes>) -> Part {
        Err(flight(async move { b.ok_or(Missed::Absent) }))
    }

    fn expect(r: Range<u64>) -> Option<Vec<u8>> {
        Some(r.map(|i| i as u8).collect())
    }

    #[rstest]
    #[case::inside_one(3..7, vec![part(0, 10)], expect(3..7))]
    #[case::one_chunk_whole(0..10, vec![part(0, 10)], expect(0..10))]
    #[case::one_short_chunk(3..7, vec![part(0, 5)], None)]
    #[case::the_last_short_chunk(3..7, vec![part(0, 7)], expect(3..7))]
    #[case::second_chunk_alone(13..17, vec![part(1, 10)], expect(13..17))]
    #[case::two_chunks(5..15, vec![part(0, 10), part(1, 10)], expect(5..15))]
    #[case::three_last_short(5..25, vec![part(0, 10), part(1, 10), part(2, 5)], expect(5..25))]
    #[case::last_too_short(5..28, vec![part(0, 10), part(1, 10), part(2, 5)], None)]
    #[case::pending_chunks(5..25, vec![part(0, 10), pending(part(1, 10).ok()), pending(part(2, 10).ok())], expect(5..25))]
    #[case::pending_one(3..7, vec![pending(part(0, 10).ok())], expect(3..7))]
    #[case::failed_chunk(5..25, vec![part(0, 10), pending(None), part(2, 10)], None)]
    #[case::failed_one(3..7, vec![pending(None)], None)]
    #[case::no_chunks(3..7, vec![], None)]
    #[case::empty_without_chunks(7..7, vec![], expect(7..7))]
    // a short chunk before the last one gives no range
    #[case::short_middle_chunk(5..25, vec![part(0, 10), part(1, 5), part(2, 10)], None)]
    fn chunks_assemble_into_the_range(
        #[case] r: Range<u64>,
        #[case] parts: Vec<Part>,
        #[case] want: Option<Vec<u8>>,
    ) {
        let got = block_on(async move { assemble(&r, 10, parts).await });
        assert_eq!(got.ok().map(|b| b.to_vec()), want);
    }

    /// The error of a chunk whose request failed is told, not that its bytes are missing.
    #[rstest]
    #[case::one(3..7, 1)]
    #[case::several(3..17, 2)]
    fn a_failed_chunk_gives_its_error(#[case] r: Range<u64>, #[case] chunks: u64) {
        let failed = Arc::new(Error::not_found("x"));
        let mut parts: Vec<Part> = (1..chunks).map(|k| part(k - 1, 10)).collect();
        let e = Arc::clone(&failed);
        parts.push(Err(flight(async move { Err(Missed::Failed(e)) })));
        match block_on(assemble(&r, 10, parts)) {
            Err(Missed::Failed(e)) => assert!(Arc::ptr_eq(&e, &failed)),
            other => panic!("{other:?}"),
        }
    }

    /// The only read of a failed request gets its error itself; each of several a storage error
    /// of the same class, place and message.
    #[test]
    fn every_reader_gets_the_error_of_the_request() {
        let e = || {
            Arc::new(Error::Storage(
                StorageError::of(StorageClass::Server, "s3://b/k").with_source("503"),
            ))
        };
        let alone = error_of_one(e());
        let shared = e();
        let copy = error_of_one(Arc::clone(&shared));
        for e in [&alone, &copy] {
            match e {
                Error::Storage(s) => {
                    assert_eq!((s.class, s.retryable), (StorageClass::Server, true));
                    assert_eq!(s.location, "s3://b/k");
                    assert_eq!(s.source.as_ref().unwrap().to_string(), "503");
                }
                other => panic!("{other:?}"),
            }
        }
        let missing = Arc::new(Error::not_found("x"));
        assert!(matches!(
            error_of_one(Arc::clone(&missing)),
            Error::Shared(_)
        ));
    }

    /// A flight is found while somebody holds it, by every key it was recorded under; once
    /// landed it leaves the table.
    #[test]
    fn flights_are_shared_until_they_land() {
        let flights = Flights::new();
        let f = flight(async { Ok(Bytes::from_static(b"abc")) });
        let serial = {
            let mut air = flights.table();
            let serial = air.serial();
            air.insert((1, 0, 3), serial, &f);
            air.insert((1, 3, 6), serial, &f);
            serial
        };
        let joined = flights.table().get(&(1, 0, 3)).unwrap();
        assert!(flights.table().get(&(1, 6, 9)).is_none());
        assert!(flights.table().get(&(2, 0, 3)).is_none());
        assert_eq!(block_on(joined).unwrap().as_ref(), b"abc");
        assert_eq!(block_on(f).unwrap().as_ref(), b"abc");
        flights.landed(serial, [(1, 0, 3), (1, 3, 6)].into_iter());
        assert_eq!(flights.len(), 0);
    }

    /// A flight nobody waits for any more is dropped, with what it held, and is not found;
    /// a later flight for the same bytes is not removed by the landing of the first.
    #[test]
    fn a_flight_nobody_waits_for_is_dropped() {
        struct Held(Arc<AtomicUsize>);
        impl Drop for Held {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let flights = Flights::new();
        let held = Held(dropped.clone());
        let f = flight(async move {
            let _held = held;
            std::future::pending::<()>().await;
            Err(Missed::Absent)
        });
        let first = {
            let mut air = flights.table();
            let serial = air.serial();
            air.insert((1, 0, 3), serial, &f);
            serial
        };
        {
            let mut f = pin!(f);
            let mut cx = Context::from_waker(Waker::noop());
            assert!(f.as_mut().poll(&mut cx).is_pending());
            assert_eq!(dropped.load(Ordering::SeqCst), 0);
        }
        assert_eq!(dropped.load(Ordering::SeqCst), 1, "the request is dropped");
        assert!(flights.table().get(&(1, 0, 3)).is_none());
        let again = flight(async { Ok(Bytes::new()) });
        let second = {
            let mut air = flights.table();
            let serial = air.serial();
            air.insert((1, 0, 3), serial, &again);
            serial
        };
        flights.landed(first, [(1, 0, 3)].into_iter());
        assert!(flights.table().get(&(1, 0, 3)).is_some());
        flights.landed(second, [(1, 0, 3)].into_iter());
        assert_eq!(flights.len(), 0);
    }

    /// Flights given up stay in the table as dead entries only until it is swept.
    #[test]
    fn dead_flights_are_swept() {
        let flights = Flights::new();
        let kept = flight(async { Err(Missed::Absent) });
        {
            let mut air = flights.table();
            let serial = air.serial();
            air.insert((0, 0, 1), serial, &kept);
        }
        for k in 1..1000u64 {
            let gone = flight(async { Err(Missed::Absent) });
            let mut air = flights.table();
            let serial = air.serial();
            air.insert((k, 0, 1), serial, &gone);
        }
        assert!(flights.len() < 130, "{}", flights.len());
        assert!(flights.table().get(&(0, 0, 1)).is_some());
    }
}
