//! Fetches in the air: the bytes of an object version that a request is bringing in, shared by
//! every read that waits for them. A flight is polled by whoever waits for it; the table holds
//! it weakly, so a flight that nobody waits for any more is dropped, and with it its request
//! and its request slot.

use std::{
    collections::HashMap,
    ops::Range,
    sync::{Mutex, MutexGuard},
};

use bytes::Bytes;
use futures_util::future::{FutureExt, Shared, WeakShared};

use crate::core::{
    cursor::saturating_usize,
    io::{BoxFut, MaybeSend},
    sync::lock,
};

/// Bytes on their way: `None` when their request failed.
pub(super) type Flight = Shared<BoxFut<'static, Option<Bytes>>>;

/// A flight as the table holds it: there while somebody waits for it.
type Waited = WeakShared<BoxFut<'static, Option<Bytes>>>;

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
pub(super) fn flight(fut: impl Future<Output = Option<Bytes>> + MaybeSend + 'static) -> Flight {
    let boxed: BoxFut<'static, Option<Bytes>> = Box::pin(fut);
    boxed.shared()
}

/// The bytes of `r` from its chunks of `chunk` bytes (None when a chunk could not be fetched).
pub(super) async fn assemble(r: &Range<u64>, chunk: u64, parts: Vec<Part>) -> Option<Bytes> {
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
        return (z <= b.len()).then(|| b.slice(a..z));
    }
    let mut got = Vec::with_capacity(parts.len());
    for part in parts {
        got.push(match part {
            Ok(b) => b,
            Err(f) => f.await?,
        });
    }
    // past the address space (32-bit targets): no buffer holds it
    let mut out = Vec::with_capacity(usize::try_from(r.end - r.start).ok()?);
    let mut pos = r.start;
    for (k, b) in got.iter().enumerate() {
        let start = base + k as u64 * chunk;
        // a short chunk before this one: bytes missing
        let a = pos.checked_sub(start)?;
        let (a, z) = (
            saturating_usize(a),
            saturating_usize(r.end - start).min(b.len()),
        );
        if a > z {
            return None;
        }
        out.extend_from_slice(&b[a..z]);
        pos = start + z as u64;
    }
    (pos == r.end).then(|| Bytes::from(out))
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Waker},
    };

    use rstest::rstest;

    use super::*;
    use crate::core::task::block_on;

    /// Chunk `k` of 10 bytes, holding bytes `10k..10k + len` (each byte its offset).
    fn part(k: u64, len: u64) -> Part {
        Ok((k * 10..k * 10 + len)
            .map(|i| i as u8)
            .collect::<Vec<u8>>()
            .into())
    }

    fn pending(b: Option<Bytes>) -> Part {
        Err(flight(async move { b }))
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
        assert_eq!(got.map(|b| b.to_vec()), want);
    }

    /// A flight is found while somebody holds it, by every key it was recorded under; once
    /// landed it leaves the table.
    #[test]
    fn flights_are_shared_until_they_land() {
        let flights = Flights::new();
        let f = flight(async { Some(Bytes::from_static(b"abc")) });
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
        assert_eq!(block_on(joined).as_deref(), Some(&b"abc"[..]));
        assert_eq!(block_on(f).as_deref(), Some(&b"abc"[..]));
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
            None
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
        let again = flight(async { Some(Bytes::new()) });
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
        let kept = flight(async { None });
        {
            let mut air = flights.table();
            let serial = air.serial();
            air.insert((0, 0, 1), serial, &kept);
        }
        for k in 1..1000u64 {
            let gone = flight(async { None });
            let mut air = flights.table();
            let serial = air.serial();
            air.insert((k, 0, 1), serial, &gone);
        }
        assert!(flights.len() < 130, "{}", flights.len());
        assert!(flights.table().get(&(0, 0, 1)).is_some());
    }
}
