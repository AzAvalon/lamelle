//! The settings of a store and their defaults.

use std::{path::PathBuf, time::Duration};

use super::adapter::FILES;
use crate::core::{
    cursor::wide,
    error::{Error, InvalidRequest, Result},
    size::ByteSize,
};

/// The default of [`StoreOptions::readahead`], and the most the readahead of one file uses: more
/// is for the look-ahead of walks.
const DEFAULT_READAHEAD: u64 = 8 << 20;
/// The largest `readahead`.
const MAX_READAHEAD: u64 = 256 << 20;

/// How an engine reads slides in object stores: its requests, its caches of object bytes, and
/// the work it does ahead of the reads.
///
/// A slide keeps to the version of each object it opened, named by the object's strong ETag: once
/// the object is replaced, reads fail and the slide must be opened again. A store that gives no
/// strong ETag (some HTTP servers) cannot tell two versions apart: if such an object is replaced
/// while a slide is open, a read may mix the bytes of both. Do not replace those objects in
/// place. Their bytes are not kept in the disk cache either.
///
/// The library builds one client per bucket or host, at its first URL, and keeps it while the
/// engine lives (`max_clients`). The client reads the environment then, once: credentials set in
/// environment variables (`AWS_SESSION_TOKEN`) and changed later are not seen, and once they
/// expire its requests are refused ([`StorageClass::Denied`](crate::StorageClass::Denied)). For
/// credentials that expire, let the client fetch them (an instance or container role, a web
/// identity), open a new engine, or hand in a client of your own that renews them.
///
/// The settings of the clients the library builds from URLs (`io_threads`, the timeouts and
/// retries, `max_clients`, `max_listed`) do not apply to a back-end a binding hands in, which
/// keeps its own.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct StoreOptions {
    /// Threads of the runtime that sends the requests (default 4, 1 to 256).
    pub io_threads: usize,
    /// Requests in flight for the whole store (default 64, at least 1, at most 2^61 - 1 on
    /// 64-bit targets): stores answer overload with errors, and more requests do not add
    /// throughput.
    pub max_requests: usize,
    /// Requests in flight to one back-end (a bucket, an HTTP host), within `max_requests`
    /// (default 0, or `max_requests`: no cap of its own; more is refused). Lower it on a server whose slides are on several
    /// back-ends, so that one slow back-end cannot take every request slot and stall the
    /// others.
    pub max_requests_per_backend: usize,
    /// Longest wait for one request, its body included (default 30 s, at most 120 s: a read of a
    /// large block on a slow link needs more than the default).
    pub request_timeout: Duration,
    /// Retries of a failed request (default 3, at most 10; 0 for none). Raise it for a job that a
    /// store slows down: when each try is refused at once, 3 retries wait about half a second in
    /// all, 10 about three seconds and at most one minute, which the default `retry_timeout`
    /// allows. When a store does not answer, `retry_timeout` ends the tries first.
    pub max_retries: usize,
    /// How long a request is tried again for, from its first try, at most 240 s. No try begins
    /// after it, and one that began before has its whole `request_timeout`: an open or a read of a
    /// store that does not answer fails after the two together at most. Default 0: twice
    /// `request_timeout`, 30 s at least, so that a request that runs into its deadline is tried
    /// again ([`StoreOptions::retry_window`]). With the default settings that is 60 s, and such an
    /// open or read fails after 60 to 90 s.
    pub retry_timeout: Duration,
    /// Clients kept, one per bucket or host (default 256, 1 to 256): past it, the clients no open slide
    /// uses are dropped.
    pub max_clients: usize,
    /// Most objects one listing reads (default and most 10,000, at least 1): a
    /// slide's directory (a DICOM series, a VSI stack) holds fewer, and a listing never pages
    /// through a whole bucket. A bound on what a server can make the library read: it can be
    /// lowered, never raised. S3, Google Cloud Storage and Azure list a directory without what its
    /// own directories hold. With an HTTP server or a client of your own, those objects count too.
    pub max_listed: usize,
    /// Cache of aligned blocks serving metadata reads and the reads of formats that fetch
    /// whole blocks (default 1 GiB, 128 MiB on 32-bit targets; 0 disables it; at most what
    /// the target addresses).
    pub block_cache_bytes: ByteSize,
    /// Largest block a read fetches (default 0: each format's own size, 1 MiB for most, 256 KiB
    /// for some; else 4 KiB to 64 MiB, rounded down to a power of two). A format's blocks
    /// serve the tiles around a read and the next reads of a scan, which pays on a store close
    /// by (S3 in the same region). On a slow link, random reads of small tiles fetch much more
    /// than they use: smaller blocks (64 KiB) fetch less, in more requests.
    pub max_block_bytes: ByteSize,
    /// Hedged requests (default on): a request still unanswered after the 95th percentile of
    /// the recent ones of its size (10 ms at least) sends a second, identical one, and the
    /// first answer wins; when one of the two fails, the other is waited for. Only with a free
    /// request slot, at most one request in twenty.
    pub hedge: bool,
    /// The most bytes one slide asks its store for ahead of its reads (default 8 MiB). 0: none, and
    /// no request is sent that no read needs.
    ///
    /// The engine recognises reads that walk a level row by row or column by column. It fetches the
    /// tiles of the windows they read next, this many bytes ahead at most, and decodes them on the
    /// cores that have nothing else to do. A request may also bring what lies between two of them,
    /// which the next rows read: as much again at most. Not in a browser, which has one thread.
    ///
    /// Until such a walk is recognised, a read that continues one of the last reads of its file
    /// fetches up to 8 MiB of the next bytes of the file in the background, or this many if that is
    /// less, and the reads after it wait for those instead of sending their own. Less than a block of
    /// the file (1 MiB or less, 2 MiB for a VMS slide with a disk cache) is none.
    ///
    /// Random reads and the reads of a viewer start neither, unless its window is 12 tiles wide or more
    /// and read tile by tile in rows: that is such a walk. Both back off when the bytes they fetched go
    /// unused. The amount is per slide, but the slides of an engine that are in stores hold at most a
    /// quarter of [`StoreOptions::block_cache_bytes`] together ahead of the reads of walks: 256 MiB needs
    /// 1 GiB there, the default. That quarter counts the bytes read from the disk cache too, and
    /// this amount does not: from the disk cache, one slide may hold more than this ahead, up to that
    /// quarter. Of what is fetched, about a quarter of the tile cache is decoded
    /// ahead for all of them, 64 MiB of pixels with the default cache; the rest waits as it is stored.
    /// Many slides at once may pass that quarter for a while, never the tile cache itself.
    ///
    /// While the reads in progress in the engine are more than three quarters of
    /// [`StoreOptions::max_requests`], or of [`StoreOptions::max_requests_per_backend`] when it is set,
    /// nothing more is prepared: these reads need the requests. With a single request at once nothing is
    /// prepared at all, and only the next bytes of a file are fetched ahead.
    ///
    /// The windows that walks read next are prepared for local files too, whatever this is, with two
    /// threads or more. All the local files of an engine hold 32 MiB together ahead of their reads, or
    /// this many bytes if that is more: raise it for the scans of files on a slow disk.
    ///
    /// More than 256 MiB is refused.
    pub readahead: ByteSize,
    /// A cache of the bytes fetched on local disk (default `None`: off). Not in a browser.
    pub disk_cache: Option<DiskCache>,
    /// A directory where the opens of slides are traced (default `None`: traces kept in memory
    /// only). The first open of a slide records what it read; the next open, in this process
    /// or another one using the directory, fetches all of it at once instead of one dependent
    /// request after the other. A trace only decides what to fetch early, so a stale one costs
    /// requests, never correctness. On Unix the files go in `lamelle-<uid>` inside the directory,
    /// readable by their owner only; elsewhere they go in the directory itself. Not in a browser.
    pub open_traces: Option<PathBuf>,
}

/// A cache of object bytes on local disk: one sparse file per object, so bytes already fetched
/// are read from local disk instead of going back to the store.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiskCache {
    /// The directory of the cache: give the library a directory of its own, used by one process
    /// at a time. On Unix the cache's files go in `lamelle-<uid>` inside it (mode 0700, files
    /// readable by their owner only), and the cache is off when that subdirectory is someone
    /// else's or open to others. On Windows they go in the directory itself, under its own
    /// permissions: give it one that other users cannot read or write. A second process runs
    /// without the cache until it gets the first one's lock, tried in the background (every
    /// 100 ms for 3 s, every 30 s after). If the lock file (`.lock`) is removed while the engine
    /// lives, its cache is off from then on.
    pub dir: PathBuf,
    /// Byte budget (default 16 GiB): past it, the least recently used objects are dropped. On a
    /// disk that is full before that, the budget becomes what the cache holds then.
    pub max_bytes: ByteSize,
    /// Keep the cache across processes (default false: its files are removed on first use).
    /// The spans of each object on disk are recorded beside it, and a later process using the
    /// directory starts with them. An object replaced in its store is fetched again.
    ///
    /// The spans are recorded at most every 2 seconds, soon after a slide is closed, and when the
    /// engine and its slides are dropped, which may take about a second. A process that ends
    /// without dropping its engine (the global one is never dropped) may leave out the bytes of
    /// its last 2 seconds: the next process fetches them again.
    pub keep: bool,
    /// A file of this size or less is downloaded whole, in the background, when it is opened
    /// (default 64 MiB). With 0, only what is read is downloaded: use it on a slow or a paid link.
    /// The limit holds for each file, not for the slide: a slide of many small files (DICOM,
    /// MIRAX) can be downloaded in full. A file larger than `max_bytes` never is.
    pub whole_object_bytes: ByteSize,
}

/// The most objects a listing may read (a limit is never raised).
pub(crate) const MAX_LISTED: usize = 10_000;

/// The smallest and the largest blocks.
const MIN_BLOCK: u64 = 4 << 10;
const MAX_BLOCK: u64 = 64 << 20;

/// The byte budget of a disk cache nobody set one for.
pub(crate) const DISK_CACHE_BYTES: ByteSize = ByteSize::gib(16);

/// The longest a request may be given (`request_timeout`), and half the longest its retries may
/// (`retry_timeout`): a request covers its body, and blocks are up to 64 MiB.
const MAX_TIMEOUT: Duration = Duration::from_secs(120);
/// The most retries of one request.
const MAX_RETRIES: usize = 10;
/// The most threads of the request runtime: four times the default request slots.
const MAX_IO_THREADS: usize = 256;

/// The most request slots (tokio's semaphore refuses more).
const MAX_REQUESTS: usize = usize::MAX >> 3;

impl Default for StoreOptions {
    fn default() -> StoreOptions {
        StoreOptions {
            io_threads: 4,
            max_requests: 64,
            max_requests_per_backend: 0,
            request_timeout: Duration::from_secs(30),
            max_retries: 3,
            retry_timeout: Duration::ZERO,
            max_clients: 256,
            max_listed: MAX_LISTED,
            // a 32-bit target's whole address space is 4 GiB at most
            block_cache_bytes: if usize::BITS < 64 {
                ByteSize::mib(128)
            } else {
                ByteSize::gib(1)
            },
            max_block_bytes: ByteSize::ZERO,
            hedge: true,
            readahead: ByteSize::bytes(DEFAULT_READAHEAD),
            disk_cache: None,
            open_traces: None,
        }
    }
}

impl DiskCache {
    /// A disk cache in `dir`, with the default budget, not kept across processes.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> DiskCache {
        DiskCache {
            dir: dir.into(),
            max_bytes: DISK_CACHE_BYTES,
            keep: false,
            whole_object_bytes: ByteSize::mib(64),
        }
    }

    /// The byte budget.
    #[must_use]
    pub fn max_bytes(mut self, bytes: ByteSize) -> DiskCache {
        self.max_bytes = bytes;
        self
    }

    /// Whether the cache is kept across processes.
    #[must_use]
    pub fn keep(mut self, on: bool) -> DiskCache {
        self.keep = on;
        self
    }

    /// The largest file downloaded whole when it is opened (0 for none).
    #[must_use]
    pub fn whole_object_bytes(mut self, bytes: ByteSize) -> DiskCache {
        self.whole_object_bytes = bytes;
        self
    }
}

impl StoreOptions {
    /// The settings of one store among `engines` that share this machine: its block cache divided
    /// between them, an eighth at least. For the Python binding, as
    /// [`EngineBuilder::one_of`](crate::EngineBuilder::one_of); not for applications.
    #[doc(hidden)]
    #[must_use]
    pub fn one_of(mut self, engines: usize) -> StoreOptions {
        let part = u64::try_from(engines.clamp(1, 8)).unwrap_or(8);
        self.block_cache_bytes = ByteSize::bytes(self.block_cache_bytes.as_bytes() / part);
        self
    }

    /// Threads of the request runtime.
    #[must_use]
    pub fn io_threads(mut self, n: usize) -> StoreOptions {
        self.io_threads = n;
        self
    }

    /// Requests in flight for the whole store.
    #[must_use]
    pub fn max_requests(mut self, n: usize) -> StoreOptions {
        self.max_requests = n;
        self
    }

    /// Requests in flight to one back-end (0: no cap of its own).
    #[must_use]
    pub fn max_requests_per_backend(mut self, n: usize) -> StoreOptions {
        self.max_requests_per_backend = n;
        self
    }

    /// The deadline of one request.
    #[must_use]
    pub fn request_timeout(mut self, d: Duration) -> StoreOptions {
        self.request_timeout = d;
        self
    }

    /// Retries of a failed request (at most 10), and how long they may go on for (at most 240 s; 0
    /// for twice the deadline of one request, 30 s at least).
    #[must_use]
    pub fn retries(mut self, n: usize, within: Duration) -> StoreOptions {
        self.max_retries = n;
        self.retry_timeout = within;
        self
    }

    /// How long a request is tried again for, from its first try: `retry_timeout`, or what it
    /// stands for when it is 0 (twice `request_timeout`, 30 s at least).
    #[must_use]
    pub fn retry_window(&self) -> Duration {
        if self.retry_timeout.is_zero() {
            self.request_timeout
                .saturating_mul(2)
                .max(Duration::from_secs(30))
        } else {
            self.retry_timeout
        }
    }

    /// Clients kept, one per bucket or host (1 to 256).
    #[must_use]
    pub fn max_clients(mut self, n: usize) -> StoreOptions {
        self.max_clients = n;
        self
    }

    /// Most objects one listing reads (at most 10,000).
    #[must_use]
    pub fn max_listed(mut self, n: usize) -> StoreOptions {
        self.max_listed = n;
        self
    }

    /// Bytes of the block cache (0 disables it).
    #[must_use]
    pub fn block_cache_bytes(mut self, bytes: ByteSize) -> StoreOptions {
        self.block_cache_bytes = bytes;
        self
    }

    /// Largest block a read fetches (0: each format's own size).
    #[must_use]
    pub fn max_block_bytes(mut self, bytes: ByteSize) -> StoreOptions {
        self.max_block_bytes = bytes;
        self
    }

    /// Hedged requests on or off.
    #[must_use]
    pub fn hedge(mut self, on: bool) -> StoreOptions {
        self.hedge = on;
        self
    }

    /// The most bytes one slide asks for ahead of its reads; 0 for none.
    #[must_use]
    pub fn readahead(mut self, bytes: ByteSize) -> StoreOptions {
        self.readahead = bytes;
        self
    }

    /// The disk cache, or none.
    #[must_use]
    pub fn disk_cache(mut self, cache: Option<DiskCache>) -> StoreOptions {
        self.disk_cache = cache;
        self
    }

    /// The directory of the open traces, or none (traces kept in memory only).
    #[must_use]
    pub fn open_traces(mut self, dir: Option<PathBuf>) -> StoreOptions {
        self.open_traces = dir;
        self
    }

    /// `Ok` when a store can run with these settings: its checks
    /// and its bounds: a setting may lower most, and raise the timeouts up to `MAX_TIMEOUT`.
    pub(crate) fn check(&self) -> Result<()> {
        let refuse = |why: &'static str| -> Result<()> {
            Err(Error::InvalidRequest(InvalidRequest::Settings(why.into())))
        };
        let d = StoreOptions::default();
        if self.max_requests == 0 {
            return refuse("a store needs one request slot at least (max_requests)");
        }
        if self.max_requests > MAX_REQUESTS {
            return refuse("a store has too many request slots (max_requests)");
        }
        if self.max_requests_per_backend > self.max_requests {
            return refuse(
                "a back-end's request slots are within the store's (max_requests_per_backend)",
            );
        }
        // the largest block cache: what the target addresses (4 GiB on 32-bit targets)
        if self.block_cache_bytes.as_bytes() > wide(usize::MAX) {
            return refuse(
                "the block cache holds what the target addresses at most (block_cache_bytes)",
            );
        }
        let block = self.max_block_bytes.as_bytes();
        if block != 0 && !(MIN_BLOCK..=MAX_BLOCK).contains(&block) {
            return refuse("a block is 4 KiB to 64 MiB (max_block_bytes)");
        }
        if self.readahead.as_bytes() > MAX_READAHEAD {
            return refuse("at most 256 MiB are asked for ahead of the reads (readahead)");
        }
        if self.io_threads == 0 || self.io_threads > MAX_IO_THREADS {
            return refuse("the request runtime runs 1 to 256 threads (io_threads)");
        }
        if self.max_listed == 0 {
            return refuse("a listing must read one object at least (max_listed)");
        }
        if self.max_listed > MAX_LISTED {
            return refuse("a listing reads 10,000 objects at most (max_listed)");
        }
        if self.max_clients == 0 || self.max_clients > d.max_clients {
            return refuse("a store keeps 1 to 256 clients (max_clients)");
        }
        if self.request_timeout.is_zero() || self.request_timeout > MAX_TIMEOUT {
            return refuse("a request is given more than 0 and at most 120 s (request_timeout)");
        }
        if self.retry_timeout > 2 * MAX_TIMEOUT {
            return refuse("retries go on for at most 240 s (retry_timeout)");
        }
        if self.max_retries > MAX_RETRIES {
            return refuse("a request is retried 10 times at most (max_retries)");
        }
        if !FILES && (self.disk_cache.is_some() || self.open_traces.is_some()) {
            return refuse("no files in a browser: no disk cache, no traces on disk");
        }
        if let Some(dc) = &self.disk_cache
            && dc.dir.as_os_str().is_empty()
        {
            return refuse("the disk cache needs a directory (disk_cache.dir)");
        }
        if self
            .open_traces
            .as_ref()
            .is_some_and(|t| t.as_os_str().is_empty())
        {
            return refuse("open traces on disk need a directory (open_traces)");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// The defaults.
    #[test]
    fn defaults() {
        let o = StoreOptions::default();
        assert_eq!((o.max_requests, o.max_requests_per_backend), (64, 0));
        let cache = if usize::BITS < 64 {
            ByteSize::mib(128)
        } else {
            ByteSize::gib(1)
        };
        assert_eq!(
            (o.block_cache_bytes, o.max_block_bytes),
            (cache, ByteSize::ZERO)
        );
        assert_eq!(o.io_threads, 4);
        assert_eq!(o.request_timeout, Duration::from_secs(30));
        assert_eq!(
            (o.max_retries, o.retry_window()),
            (3, Duration::from_secs(60))
        );
        assert_eq!((o.max_clients, o.max_listed), (256, 10_000));
        assert!(o.hedge);
        assert_eq!(o.readahead, ByteSize::mib(8));
        assert!(o.check().is_ok());
        assert_eq!((o.disk_cache, o.open_traces), (None, None));
        let d = DiskCache::new("d");
        assert_eq!((d.max_bytes, d.keep), (ByteSize::gib(16), false));
        assert_eq!(d.whole_object_bytes, ByteSize::mib(64));
    }

    /// What is asked for ahead of the reads is 256 MiB at most.
    #[test]
    fn readahead_is_bounded() {
        let with = |bytes| StoreOptions::default().readahead(bytes).check();
        assert!(with(ByteSize::mib(256)).is_ok());
        let err = with(ByteSize::bytes((256 << 20) + 1)).unwrap_err();
        assert!(err.to_string().contains("256 MiB"), "{err}");
    }

    /// The setters set their field and nothing else.
    #[test]
    fn setters() {
        let o = StoreOptions::default()
            .io_threads(2)
            .max_requests(8)
            .max_requests_per_backend(4)
            .request_timeout(Duration::from_secs(5))
            .retries(1, Duration::from_secs(2))
            .max_clients(3)
            .max_listed(50)
            .block_cache_bytes(ByteSize::bytes(7))
            .max_block_bytes(ByteSize::kib(64))
            .hedge(false)
            .readahead(ByteSize::ZERO)
            .disk_cache(Some(
                DiskCache::new("c")
                    .max_bytes(ByteSize::bytes(9))
                    .keep(true)
                    .whole_object_bytes(ByteSize::bytes(6)),
            ))
            .open_traces(Some("t".into()));
        assert_eq!(
            (o.io_threads, o.max_requests, o.max_requests_per_backend),
            (2, 8, 4)
        );
        assert_eq!(o.request_timeout, Duration::from_secs(5));
        assert_eq!(
            (o.max_retries, o.retry_timeout),
            (1, Duration::from_secs(2))
        );
        assert_eq!(
            (o.max_clients, o.max_listed, o.block_cache_bytes),
            (3, 50, ByteSize::bytes(7))
        );
        assert_eq!(o.max_block_bytes, ByteSize::kib(64));
        assert!(!o.hedge && o.readahead == ByteSize::ZERO);
        let d = o.disk_cache.clone().unwrap();
        assert_eq!(
            (d.dir, d.max_bytes, d.keep, d.whole_object_bytes),
            ("c".into(), ByteSize::bytes(9), true, ByteSize::bytes(6))
        );
        assert_eq!(o.open_traces, Some("t".into()));
    }

    /// Settings a store cannot run with are refused: no request slot, no I/O thread, a listing
    /// of nothing, a request with no time; and a listing cap above the library's (14.6: a
    /// limit is lowered, never raised).
    #[test]
    fn settings_a_store_cannot_run_with() {
        let bad = [
            StoreOptions::default().max_requests(0),
            StoreOptions::default().io_threads(0),
            StoreOptions::default().max_listed(0),
            StoreOptions::default().max_listed(MAX_LISTED + 1),
            StoreOptions::default().max_listed(usize::MAX),
            StoreOptions::default().request_timeout(Duration::ZERO),
            // the checks
            StoreOptions::default().disk_cache(Some(DiskCache::new(""))),
            StoreOptions::default().open_traces(Some(PathBuf::new())),
            // bounds raised
            StoreOptions::default().max_clients(257),
            StoreOptions::default().max_clients(usize::MAX),
            StoreOptions::default().max_clients(0),
            StoreOptions::default().request_timeout(MAX_TIMEOUT + Duration::from_nanos(1)),
            StoreOptions::default().request_timeout(Duration::MAX),
            StoreOptions::default().retries(MAX_RETRIES + 1, Duration::from_secs(30)),
            StoreOptions::default().retries(3, 2 * MAX_TIMEOUT + Duration::from_nanos(1)),
            StoreOptions::default().retries(usize::MAX, Duration::MAX),
            StoreOptions::default().io_threads(257),
            StoreOptions::default().io_threads(100_000),
            StoreOptions::default().max_block_bytes(ByteSize::bytes(1)),
            StoreOptions::default().max_block_bytes(ByteSize::bytes((4 << 10) - 1)),
            StoreOptions::default().max_block_bytes(ByteSize::bytes((64 << 20) + 1)),
            StoreOptions::default().max_block_bytes(ByteSize::bytes(u64::MAX)),
        ];
        for o in bad {
            assert!(
                matches!(
                    o.check(),
                    Err(Error::InvalidRequest(InvalidRequest::Settings(_)))
                ),
                "{o:?}"
            );
        }
    }

    /// The capacities have upper bounds: request slots
    /// (2^61 - 1 on 64-bit targets, the semaphore refuses more), a back-end's within the store's
    /// (more is ignored), a block cache the target can address.
    #[test]
    fn capacities_are_bounded() {
        let bad = [
            StoreOptions::default().max_requests(MAX_REQUESTS + 1),
            StoreOptions::default().max_requests(usize::MAX),
            StoreOptions::default().max_requests_per_backend(65),
            StoreOptions::default()
                .max_requests(8)
                .max_requests_per_backend(usize::MAX),
        ];
        for o in bad {
            assert!(
                matches!(
                    o.check(),
                    Err(Error::InvalidRequest(InvalidRequest::Settings(_)))
                ),
                "{o:?}"
            );
        }
        let good = [
            StoreOptions::default().max_requests(MAX_REQUESTS),
            StoreOptions::default().max_requests_per_backend(64),
            StoreOptions::default()
                .max_requests(MAX_REQUESTS)
                .max_requests_per_backend(MAX_REQUESTS),
            StoreOptions::default().block_cache_bytes(ByteSize::bytes(wide(usize::MAX))),
        ];
        for o in good {
            assert!(o.check().is_ok(), "{o:?}");
        }
        let past = StoreOptions::default()
            .block_cache_bytes(ByteSize::bytes(wide(usize::MAX).saturating_add(1)));
        assert_eq!(past.check().is_ok(), usize::BITS == 64, "{past:?}");
    }

    /// Every bound can be lowered, and kept at its default: one client, one listed object,
    /// no retry, a millisecond's deadline.
    #[test]
    fn bounds_can_be_lowered() {
        let low = StoreOptions::default()
            .max_clients(1)
            .max_listed(1)
            .retries(0, Duration::from_millis(1))
            .request_timeout(Duration::from_millis(1))
            .io_threads(1);
        assert!(low.check().is_ok());
        assert!(StoreOptions::default().io_threads(256).check().is_ok());
        // the timeouts go up to 120 s and 240 s and the retries to 10, not past
        assert!(
            StoreOptions::default()
                .request_timeout(MAX_TIMEOUT)
                .retries(MAX_RETRIES, 2 * MAX_TIMEOUT)
                .check()
                .is_ok()
        );
        assert!(
            StoreOptions::default()
                .disk_cache(Some(DiskCache::new("d")))
                .open_traces(Some("t".into()))
                .check()
                .is_ok()
        );
    }

    /// Retries nobody bounded go on for as long as two requests that run into their deadline.
    #[rstest]
    #[case::the_default(30, 0, 60)]
    #[case::short_requests(5, 0, 30)]
    #[case::the_longest_requests(120, 0, 240)]
    #[case::given(60, 10, 10)]
    fn retries_go_on_for(#[case] request: u64, #[case] given: u64, #[case] want: u64) {
        let o = StoreOptions::default()
            .request_timeout(Duration::from_secs(request))
            .retries(3, Duration::from_secs(given));
        assert!(o.check().is_ok());
        assert_eq!(o.retry_window(), Duration::from_secs(want));
    }

    /// The listing cap can be lowered down to one object, and kept at the library's.
    #[test]
    fn the_listing_cap_can_only_be_lowered() {
        for n in [1, 50, MAX_LISTED - 1, MAX_LISTED] {
            assert!(StoreOptions::default().max_listed(n).check().is_ok(), "{n}");
        }
        // the engine refuses a raised cap when it is built
        let raised = crate::Engine::builder()
            .threads(1)
            .store(StoreOptions::default().max_listed(MAX_LISTED + 1))
            .build();
        assert!(matches!(
            raised,
            Err(Error::InvalidRequest(InvalidRequest::Settings(_)))
        ));
    }
}
