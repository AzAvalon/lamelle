//! A companion file opened on its first read ([`OpenCtx::open_lazy`](super::OpenCtx::open_lazy)):
//! MIRAX opens its data files so, and an open on a store makes no request for the files it
//! does not read.

use std::{
    ops::Range,
    sync::{Arc, Mutex, OnceLock},
};

use bytes::Bytes;
use futures_util::future::{FutureExt, WeakShared};

use crate::core::{
    error::{CorruptKind, Error, Result, corrupt},
    io::{Access, Advice, Blob, BoxFut, Dir, MaybeSend, ProfileId, ToFetch, Version, read_many},
    sync::lock,
};

/// The open of a lazy file.
type Open = BoxFut<'static, std::result::Result<Arc<dyn Blob>, Arc<Error>>>;

/// Where a lazy file's open is.
enum State {
    /// Not opened, or the last open failed as the storage may not next time.
    Idle,
    /// Opening: the reads that come wait for this open instead of starting their own. Only the
    /// reads hold it: once they are all dropped it is gone, with the place of its request at the
    /// store, and the next read opens the file again.
    Opening(WeakShared<Open>),
    /// The open failed as it would again (the file is missing or refused): every read fails so.
    Failed(Arc<Error>),
}

/// A file of the slide opened on its first read, then read as the file itself. Until then it has no
/// version, so the slide that names it gets an identity of its own. Its length is unknown until
/// then too: [`Blob::len`] answers `u64::MAX`, and a read past the file's end fails when the file
/// is open.
pub(super) struct LazyBlob {
    dir: Arc<dyn Dir>,
    /// Jailed, relative to `dir`.
    path: String,
    profile: ProfileId,
    open: OnceLock<Arc<dyn Blob>>,
    state: Mutex<State>,
}

impl LazyBlob {
    pub(super) fn new(dir: Arc<dyn Dir>, path: String, profile: ProfileId) -> LazyBlob {
        LazyBlob {
            dir,
            path,
            profile,
            open: OnceLock::new(),
            state: Mutex::new(State::Idle),
        }
    }

    /// The file, opened now by this read or by the one it waits for. An error that says
    /// something of the file is kept; a failed request of the storage is not, and the next read
    /// tries again.
    pub(super) async fn opened(&self) -> Result<Arc<dyn Blob>> {
        if let Some(b) = self.open.get() {
            return Ok(Arc::clone(b));
        }
        let flight = {
            let mut state = lock(&self.state);
            let running = match &*state {
                State::Failed(e) => return Err(Error::Shared(Arc::clone(e))),
                State::Opening(f) => f.upgrade(),
                State::Idle => None,
            };
            // the file was opened (and the state set back to idle) between the look above and
            // this lock: it is set under this lock, so this look is the last word
            if let Some(b) = self.open.get() {
                return Ok(Arc::clone(b));
            }
            match running {
                Some(f) => f,
                None => {
                    let (dir, path, profile) =
                        (Arc::clone(&self.dir), self.path.clone(), self.profile);
                    let fut: Open = Box::pin(async move {
                        let blob = dir.open(&path).await.map_err(Arc::new)?;
                        blob.advise(Advice::Profile(profile));
                        Ok(blob)
                    });
                    let f = fut.shared();
                    // none only once it was polled to its end
                    if let Some(weak) = f.downgrade() {
                        *state = State::Opening(weak);
                    }
                    f
                }
            }
        };
        let got = flight.clone().await;
        let mut state = lock(&self.state);
        // the first read back from this open settles the state; a later open is not touched
        let ours = matches!(&*state, State::Opening(f)
            if f.upgrade().is_some_and(|f| f.ptr_eq(&flight)));
        match got {
            Ok(blob) => {
                let blob = Arc::clone(self.open.get_or_init(|| blob));
                if ours {
                    *state = State::Idle;
                }
                Ok(blob)
            }
            Err(e) => {
                if ours {
                    *state = if lasting(&e) {
                        State::Failed(Arc::clone(&e))
                    } else {
                        State::Idle
                    };
                }
                Err(Error::Shared(e))
            }
        }
    }

    /// Refuses ranges past the end of the file, once it is open.
    fn check(&self, blob: &dyn Blob, ranges: &[Range<u64>]) -> Result<()> {
        let len = blob.len();
        match ranges.iter().find(|r| r.start > r.end || r.end > len) {
            None => Ok(()),
            Some(r) => Err(corrupt(
                CorruptKind::OutOfRange,
                format!(
                    "{}: bytes {}..{} past the end of a file of {len} bytes",
                    self.path, r.start, r.end
                ),
            )),
        }
    }
}

/// An error that says something of the file, the same at every open; not a failed request of
/// the storage, an I/O error (no file descriptor left, a fault of the disk) or a cancelled one.
pub(super) fn lasting(e: &Error) -> bool {
    match e {
        Error::Storage(_) | Error::Io(_) | Error::Cancelled | Error::NotAdmitted => false,
        Error::Shared(e) => lasting(e),
        _ => true,
    }
}

impl Blob for LazyBlob {
    fn len(&self) -> u64 {
        self.open.get().map_or(u64::MAX, |b| b.len())
    }

    fn version(&self) -> Option<Version> {
        self.open.get().and_then(|b| b.version())
    }

    fn place(&self) -> Option<String> {
        self.open.get().and_then(|b| b.place())
    }

    fn kept_table(&self, name: &str) -> Option<Bytes> {
        self.open.get()?.kept_table(name)
    }

    fn keep_table(&self, name: &str, table: &dyn Fn() -> Bytes) {
        if let Some(b) = self.open.get() {
            b.keep_table(name, table);
        }
    }

    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        self.open.get()?.try_get(range)
    }

    fn try_get_batch(&self, ranges: &[Range<u64>], why: Access) -> Vec<Option<Bytes>> {
        match self.open.get() {
            Some(b) => b.try_get_batch(ranges, why),
            None => vec![None; ranges.len()],
        }
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            let blob = self.opened().await?;
            self.check(blob.as_ref(), ranges)?;
            read_many(blob.as_ref(), ranges, why).await
        })
    }

    fn get_spare<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
        why: Access,
    ) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            // opening a file sends a read's request: the first read that needs the file opens it
            let blob = self.open.get().ok_or(Error::NotAdmitted)?;
            self.check(blob.as_ref(), ranges)?;
            blob.get_spare(ranges, why).await
        })
    }

    fn to_fetch(&self, ranges: &[Range<u64>]) -> ToFetch {
        self.open
            .get()
            .map_or_else(ToFetch::default, |blob| blob.to_fetch(ranges))
    }

    /// Opening the file is none: it is asked for once, also when all its bytes are on this machine.
    fn store_waits(&self) -> u64 {
        self.open.get().map_or(0, |blob| blob.store_waits())
    }

    fn advise(&self, advice: Advice) {
        // before the open, a hint for bytes of a file not opened yet is dropped; the profile is
        // given at the open
        if let Some(b) = self.open.get() {
            b.advise(advice);
        }
    }

    fn fetch_ahead(&self, ranges: Vec<Range<u64>>) -> Option<Box<dyn MaybeSend>> {
        self.open.get()?.fetch_ahead(ranges)
    }
}

#[cfg(test)]
#[allow(
    clippy::single_range_in_vec_init,
    reason = "the tests read batches of one range"
)]
mod tests {
    use std::{
        future::Future,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll},
    };

    use super::LazyBlob;
    use crate::core::{
        error::{Error, ErrorKind, Result, StorageClass, StorageError},
        io::{Access, Blob, BoxFut, Dir, Entry, MemBlob, ProfileId},
        task::block_on,
    };

    /// A directory of one file `f` (bytes 0 to 99), counting its opens; its first `fail` opens
    /// fail with `how`. Each open is pending `waits` times before it ends.
    struct Opens {
        opens: AtomicUsize,
        fail: usize,
        how: fn() -> Error,
        waits: AtomicUsize,
        /// Times an open was pending.
        pending: AtomicUsize,
    }

    /// Pending `n` times (waking its task each time), then ready.
    struct Pending(usize);

    impl Future for Pending {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.0 == 0 {
                return Poll::Ready(());
            }
            self.0 -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }

    impl Dir for Opens {
        fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
            Box::pin(async move {
                let n = self.opens.fetch_add(1, Ordering::SeqCst);
                let waits = self.waits.load(Ordering::SeqCst);
                self.pending.fetch_add(waits, Ordering::SeqCst);
                Pending(waits).await;
                if path != "f" {
                    return Err(Error::not_found(path));
                }
                if n < self.fail {
                    return Err((self.how)());
                }
                let blob: Arc<dyn Blob> = Arc::new(MemBlob::new((0..100u8).collect::<Vec<_>>()));
                Ok(blob)
            })
        }

        fn list<'a>(&'a self, _: &'a str, _: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn is_dir<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<bool>> {
            Box::pin(async { Ok(false) })
        }
    }

    fn lazy(path: &str, fail: usize, how: fn() -> Error) -> (Arc<Opens>, LazyBlob) {
        let dir = Arc::new(Opens {
            opens: AtomicUsize::new(0),
            fail,
            how,
            waits: AtomicUsize::new(0),
            pending: AtomicUsize::new(0),
        });
        let blob = LazyBlob::new(
            Arc::clone(&dir) as Arc<dyn Dir>,
            path.into(),
            ProfileId::MRXS,
        );
        (dir, blob)
    }

    fn reset() -> Error {
        Error::Storage(StorageError::of(StorageClass::Timeout, "f"))
    }

    /// Nothing is opened before the first read; then once, for every read after it; length and
    /// version are the file's from then on.
    #[test]
    fn opened_once_on_the_first_read() {
        let (dir, blob) = lazy("f", 0, reset);
        assert_eq!(dir.opens.load(Ordering::SeqCst), 0);
        assert_eq!(blob.len(), u64::MAX);
        assert!(blob.try_get(0..4).is_none());
        let got = block_on(blob.get(&[2..4, 98..100], Access::Tiles)).unwrap();
        assert_eq!(got, vec![vec![2u8, 3], vec![98, 99]]);
        block_on(blob.get(&[0..1], Access::Tiles)).unwrap();
        assert_eq!(dir.opens.load(Ordering::SeqCst), 1);
        assert_eq!(blob.len(), 100);
        assert_eq!(blob.store_waits(), 0, "for its bytes");
        assert_eq!(blob.try_get(5..6).unwrap(), vec![5u8]);
    }

    /// Bytes past the file's end fail the read that asks for them, not the file.
    #[test]
    fn a_range_past_the_end_fails_its_read() {
        let (_, blob) = lazy("f", 0, reset);
        let e = block_on(blob.get(&[90..101], Access::Tiles)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
        assert!(block_on(blob.get(&[90..100], Access::Tiles)).is_ok());
    }

    /// An I/O error of the open (no file descriptor left).
    fn no_descriptor() -> Error {
        Error::Io(std::io::Error::from_raw_os_error(24))
    }

    /// A missing file fails every read, opened once; a failed request of the storage and an
    /// I/O error are tried again by the next read.
    #[rstest::rstest]
    #[case::storage(reset)]
    #[case::io(no_descriptor)]
    fn a_missing_file_is_kept_a_failed_request_is_not(#[case] how: fn() -> Error) {
        let (dir, blob) = lazy("g", 0, how);
        for _ in 0..3 {
            let e = block_on(blob.get(&[0..1], Access::Tiles)).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::NotFound);
        }
        assert_eq!(dir.opens.load(Ordering::SeqCst), 1);

        let (dir, blob) = lazy("f", 2, how);
        for _ in 0..2 {
            let e = block_on(blob.get(&[0..1], Access::Tiles)).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Retryable);
        }
        assert_eq!(
            block_on(blob.get(&[0..1], Access::Tiles)).unwrap(),
            vec![vec![0u8]]
        );
        assert_eq!(dir.opens.load(Ordering::SeqCst), 3);
    }

    /// Reads that start together share one open, the open still pending when the others
    /// come (it waits once before it ends).
    #[rstest::rstest]
    #[case::at_once(0)]
    #[case::pending(1)]
    fn reads_together_share_one_open(#[case] waits: usize) {
        let (dir, blob) = lazy("f", 0, reset);
        dir.waits.store(waits, Ordering::SeqCst);
        let ranges: Vec<_> = (0..8u64).map(|i| [i..i + 1]).collect();
        let reads = ranges.iter().map(|r| blob.get(r, Access::Tiles));
        let got = block_on(futures_util::future::join_all(reads));
        assert!(got.iter().all(Result::is_ok));
        assert_eq!(dir.opens.load(Ordering::SeqCst), 1);
        assert_eq!(dir.pending.load(Ordering::SeqCst), waits);
    }

    /// A first read dropped while the file opens drops the open too, with the request it holds;
    /// the next read opens the file again.
    #[test]
    fn a_dropped_first_read_ends_its_open() {
        let (dir, blob) = lazy("f", 0, reset);
        dir.waits.store(1, Ordering::SeqCst);
        let ranges = [1..2];
        let mut read = blob.get(&ranges, Access::Tiles);
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(read.as_mut().poll(&mut cx).is_pending());
        // the open holds the directory
        assert_eq!(Arc::strong_count(&dir), 3);
        drop(read);
        assert_eq!(
            Arc::strong_count(&dir),
            2,
            "the open goes on without its read"
        );
        let got = block_on(blob.get(&ranges, Access::Tiles)).unwrap();
        assert_eq!(got, vec![vec![1u8]]);
        assert_eq!(dir.opens.load(Ordering::SeqCst), 2);
    }

    /// A read that finds the file not open yet, then takes the lock of the state after the
    /// first open has settled (the file open, the state idle again), takes that file: it opens
    /// nothing more (one round in 20 would otherwise make a second store request, the file
    /// opened twice by 8 threads' first reads). The test holds the lock while the read
    /// thread comes to it, then settles the open as the first read does.
    #[test]
    fn a_read_behind_a_settled_open_opens_nothing() {
        let (dir, blob) = lazy("f", 0, reset);
        let blob = Arc::new(blob);
        let state = super::lock(&blob.state);
        let read = {
            let blob = Arc::clone(&blob);
            std::thread::spawn(move || block_on(blob.get(&[3..5], Access::Tiles)))
        };
        // the read sees no file, then waits for the lock
        std::thread::sleep(std::time::Duration::from_millis(100));
        let file: Arc<dyn Blob> = Arc::new(MemBlob::new((0..100u8).collect::<Vec<_>>()));
        assert!(blob.open.set(file).is_ok());
        assert!(matches!(*state, super::State::Idle));
        drop(state);
        assert_eq!(read.join().unwrap().unwrap(), vec![vec![3u8, 4]]);
        assert_eq!(dir.opens.load(Ordering::SeqCst), 0);
    }

    /// 8 threads' first reads at once, 300 times, each time on a new file: one open each time
    /// (the MIRAX race, here without a slide).
    #[test]
    fn first_reads_on_threads_share_one_open() {
        for round in 0..300 {
            let (dir, blob) = lazy("f", 0, reset);
            let blob = Arc::new(blob);
            let bar = Arc::new(std::sync::Barrier::new(8));
            let reads: Vec<_> = (0..8u64)
                .map(|i| {
                    let (blob, bar) = (Arc::clone(&blob), Arc::clone(&bar));
                    std::thread::spawn(move || {
                        bar.wait();
                        block_on(blob.get(&[i..i + 1], Access::Tiles))
                    })
                })
                .collect();
            for r in reads {
                r.join().unwrap().unwrap();
            }
            assert_eq!(dir.opens.load(Ordering::SeqCst), 1, "round {round}");
        }
    }
}
