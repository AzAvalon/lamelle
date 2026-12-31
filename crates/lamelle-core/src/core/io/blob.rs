//! The two traits every byte comes through, and the reads parsers make with them.
//!
//! Neither trait blocks. A source that already holds the bytes answers [`Blob::try_get`]
//! without creating a future, so the local fast path costs nothing.

use std::{ops::Range, sync::Arc};

use bytes::Bytes;

use super::{BoxFut, MaybeSend, MaybeSync};
use crate::core::error::{
    BoxError, Corrupt, CorruptKind, Error, Result, StorageClass, StorageError,
};

/// One immutable version of one file or object.
#[allow(
    clippy::len_without_is_empty,
    reason = "a blob of 0 bytes is a file like another"
)]
pub trait Blob: MaybeSend + MaybeSync + 'static {
    /// The length in bytes.
    fn len(&self) -> u64;
    /// Identity of this version (ETag, or length and mtime). `None`: not cacheable across opens.
    fn version(&self) -> Option<Version>;
    /// Bytes already in memory: the file map, a cached block. Never waits, never does I/O.
    /// `None` means "ask with `get`", not "out of range".
    fn try_get(&self, range: Range<u64>) -> Option<Bytes>;
    /// Every range of a batch, fetched together, in the order asked. Ranges are within `len`.
    /// An empty batch answers an empty vector without I/O. Each answer has exactly the length
    /// asked; a short one is [`Error::Storage`].
    ///
    /// The engine's own threads may poll the future, outside any async runtime of the
    /// application: one that needs its runtime enters it, or hands the work to a task there.
    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>>;
    /// [`Blob::get`] for speculation: bytes nobody waits for yet. A store sends the requests it
    /// needs only while no read waits for a request slot, on some of the slots only, and waits for
    /// its turn before it records them as on their way: a read of the same bytes meanwhile sends
    /// its own request, which this then uses. Bytes in memory, on disk or on their way are given
    /// as `get` gives them. Dropped while it waits, it leaves nothing behind; dropped after, it is
    /// `get` dropped. Once woken it must be polled or dropped: it keeps its turn for a slot until
    /// then, and the other fetches wait. A store with no slot to spare answers
    /// [`Error::NotAdmitted`] at once.
    /// Lamelle's own sources only.
    #[doc(hidden)]
    fn get_spare<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
        why: Access,
    ) -> BoxFut<'a, Result<Vec<Bytes>>> {
        self.get(ranges, why)
    }
    /// What [`Blob::get_spare`] of tiles would ask a store for now, and read from the disk cache.
    /// Never waits. Lamelle's own sources only.
    #[doc(hidden)]
    fn to_fetch(&self, _ranges: &[Range<u64>]) -> ToFetch {
        ToFetch::default()
    }
    /// How many times a read of this blob had to wait for a store so far, readahead under way
    /// included. Lamelle's own sources only.
    #[doc(hidden)]
    fn store_waits(&self) -> u64 {
        0
    }
    /// A hint. Sources may ignore it.
    fn advise(&self, _advice: Advice) {}
    /// [`Advice::WillNeed`] for one read: what a store fetches for it ends when the value returned
    /// is dropped. Lamelle's own sources only.
    #[doc(hidden)]
    fn fetch_ahead(&self, ranges: Vec<Range<u64>>) -> Option<Box<dyn MaybeSend>> {
        self.advise(Advice::WillNeed(ranges));
        None
    }
    /// [`Blob::try_get`] of every range of one read's batch, in the order asked: one answer per
    /// range. A source that follows its readers (a mapped local file reading ahead of a scan)
    /// tells one read's chunks from the next read's by it, and a store reads ahead only of
    /// batches that are not `Access::Metadata` (`why`). Lamelle's own sources only.
    #[doc(hidden)]
    fn try_get_batch(&self, ranges: &[Range<u64>], _why: Access) -> Vec<Option<Bytes>> {
        ranges.iter().map(|r| self.try_get(r.clone())).collect()
    }
    /// Where the bytes live as a binding's back-end names them (a URL as given, without its
    /// fragment), the same in every engine that reads them. `None`: no such name, and parsed tables
    /// of the blob are not shared between engines. Lamelle's own sources only.
    #[doc(hidden)]
    fn place(&self) -> Option<String> {
        None
    }
    /// The bytes [`Blob::keep_table`] kept under `name` for this version of the blob, if they are
    /// still there. They come from a disk: the caller checks them as it checks a file. Lamelle's
    /// own sources only.
    #[doc(hidden)]
    fn kept_table(&self, _name: &str) -> Option<Bytes> {
        None
    }
    /// Keeps the bytes of a parsed table, costly to build from the blob, for its next opens.
    /// `table` makes the bytes, and is called only when there is a place to keep them. Nothing says
    /// whether they are kept. Lamelle's own sources only.
    #[doc(hidden)]
    fn keep_table(&self, _name: &str, _table: &dyn Fn() -> Bytes) {}
}

/// What some ranges need that is not in memory, with what is read around them.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToFetch {
    /// Those a store is asked for: neither in memory, nor on disk, nor on their way.
    pub(crate) bytes: u64,
    /// Those read from the disk cache.
    pub(crate) on_disk: u64,
}

impl ToFetch {
    /// The memory they take once they are here.
    pub(crate) fn in_memory(self) -> u64 {
        self.bytes.saturating_add(self.on_disk)
    }

    pub(crate) fn plus(self, other: ToFetch) -> ToFetch {
        ToFetch {
            bytes: self.bytes.saturating_add(other.bytes),
            on_disk: self.on_disk.saturating_add(other.on_disk),
        }
    }

    pub(crate) fn minus(self, other: ToFetch) -> ToFetch {
        ToFetch {
            bytes: self.bytes.saturating_sub(other.bytes),
            on_disk: self.on_disk.saturating_sub(other.on_disk),
        }
    }
}

/// What a read is for, so a source can choose how to fetch it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Headers, directories, tables.
    Metadata,
    /// Chunks of a region.
    Tiles,
    /// Chunks of a scan, read in order.
    Scan,
}

/// A hint about reads to come.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Advice {
    /// Start fetching these ranges; nobody waits for them.
    WillNeed(Vec<Range<u64>>),
    /// A scan follows.
    Sequential,
    /// What the scans of this file read next is asked for with [`Blob::get_spare`] (`on`), and not any
    /// more (not `on`). A source does not read ahead by itself meanwhile when it has a disk cache and
    /// steps of 2 MiB or more, or when that is to be `alone`.
    #[doc(hidden)]
    Led { on: bool, alone: bool },
    /// The library's own stores: which fetch profile applies. Opaque to users.
    #[doc(hidden)]
    Profile(ProfileId),
}

/// A fetch profile of the library's stores.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProfileId(pub(crate) u16);

/// The profiles a driver names. The store keeps one row of fetch policy for each.
impl ProfileId {
    /// A file whose format is not known, or has no profile of its own.
    pub(crate) const DEFAULT: ProfileId = ProfileId(0);
    pub(crate) const APERIO: ProfileId = ProfileId(1);
    pub(crate) const NDPI: ProfileId = ProfileId(2);
    pub(crate) const BIF: ProfileId = ProfileId(3);
    pub(crate) const PHILIPS_TIFF: ProfileId = ProfileId(4);
    pub(crate) const ISYNTAX: ProfileId = ProfileId(5);
    pub(crate) const MRXS: ProfileId = ProfileId(6);
    pub(crate) const DICOM: ProfileId = ProfileId(7);
    pub(crate) const GENERIC_TIFF: ProfileId = ProfileId(8);
    pub(crate) const LEICA: ProfileId = ProfileId(9);
    pub(crate) const VMS: ProfileId = ProfileId(10);
    pub(crate) const VSI: ProfileId = ProfileId(11);
    pub(crate) const ZARR: ProfileId = ProfileId(12);
}

/// The identity of one version of a file's bytes, the same for every open of it: what is
/// parsed from a file can be kept for it. Typed fields, not text: two versions never share a
/// key.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Version {
    /// An object version: its entity tag and its length.
    Object {
        /// The entity tag, as the store sent it.
        etag: Arc<str>,
        /// The length in bytes.
        len: u64,
    },
    /// A local file: device, inode, size, and modification and status-change times (ns). Writing
    /// the file changes its status-change time, which only root can set back.
    Local {
        /// Device number.
        dev: u64,
        /// Inode number.
        ino: u64,
        /// Length in bytes.
        len: u64,
        /// Modification time (ns).
        mtime: i128,
        /// Status-change time (ns).
        ctime: i128,
    },
    /// Any other identity a source gives its bytes: equal tags, equal bytes.
    Tag(Arc<str>),
}

/// A place holding the files of one slide. Paths are `/`-separated and relative to it;
/// `..`, absolute paths and empty segments are refused (`path::jail`).
pub trait Dir: MaybeSend + MaybeSync + 'static {
    /// The file at `path`; [`Error::NotFound`] when there is none.
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>>;
    /// [`Dir::open`] of a file that is read whole, once: one tile. A local one is not mapped, as
    /// mapping it costs more than reading it, and the system is asked to read it now.
    fn open_whole<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
        self.open(path)
    }
    /// What is directly in the directory `path` ("" for the top), sorted by path: at most
    /// `max` entries, more is an error. A directory with nothing in it, or none at all, lists
    /// nothing.
    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>>;
    /// Whether `path` is a directory with something in it.
    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<bool>>;
}

/// One thing in a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Its path, relative to the [`Dir`]: the listed path joined with its name.
    pub path: String,
    /// Bytes of a file; 0 for a directory.
    pub len: u64,
    /// Whether it is a directory.
    pub is_dir: bool,
}

/// `try_get`, else one awaited `get`. Local files and warm caches never yield.
pub async fn read(blob: &dyn Blob, range: Range<u64>, why: Access) -> Result<Bytes> {
    within(blob, &range)?;
    if let Some(b) = blob.try_get(range.clone()) {
        return exact(b, &range);
    }
    let mut got = blob.get(std::slice::from_ref(&range), why).await?;
    match (got.pop(), got.is_empty()) {
        (Some(b), true) => exact(b, &range),
        _ => Err(short(
            "a batch of one range answered with another count of ranges",
        )),
    }
}

/// Most bytes of one range of a metadata read that lamelle's store reads through its blocks
/// and keeps: headers, directories, small tables. A longer range is read exactly and
/// kept nowhere. A reader whose long reads must stay at hand (a scan piece, whose bytes the
/// tiles read next) asks for them in ranges of this size at most.
pub(crate) const METADATA_BLOCK_BYTES: u64 = 64 << 10;

/// Whether `blob` is a local file, as its version says: a read of it costs a system call, not
/// a round trip, and nothing keeps its blocks. Reads shaped for a store (several windows at
/// once, long ranges cut to [`METADATA_BLOCK_BYTES`]) only cost it more calls and copies. A
/// local file changed since its open has no version and reads as a store's would.
pub(crate) fn local_file(blob: &dyn Blob) -> bool {
    matches!(blob.version(), Some(Version::Local { .. }))
}

/// `try_get` for each range (one batch, [`Blob::try_get_batch`]), then one awaited `get` for
/// those it did not answer, in the order asked. Local files and warm caches never yield; an
/// empty slice does no I/O.
pub async fn read_many(blob: &dyn Blob, ranges: &[Range<u64>], why: Access) -> Result<Vec<Bytes>> {
    for r in ranges {
        within(blob, r)?;
    }
    let mut out = blob.try_get_batch(ranges, why);
    if out.len() != ranges.len() {
        return Err(short(format!(
            "a batch of {} ranges answered from memory with {}",
            ranges.len(),
            out.len()
        )));
    }
    let missing: Vec<Range<u64>> = ranges
        .iter()
        .zip(&out)
        .filter(|(_, b)| b.is_none())
        .map(|(r, _)| r.clone())
        .collect();
    if !missing.is_empty() {
        let got = blob.get(&missing, why).await?;
        if got.len() != missing.len() {
            return Err(short(format!(
                "a batch of {} ranges answered with {}",
                missing.len(),
                got.len()
            )));
        }
        let mut got = got.into_iter();
        for slot in out.iter_mut().filter(|b| b.is_none()) {
            *slot = got.next();
        }
    }
    ranges
        .iter()
        .zip(out)
        .map(|(r, b)| match b {
            Some(b) => exact(b, r),
            None => Err(short("a range left unanswered")),
        })
        .collect()
}

/// `Ok` when `range` is a range of the blob.
pub(crate) fn within(blob: &dyn Blob, range: &Range<u64>) -> Result<()> {
    let len = blob.len();
    if range.start <= range.end && range.end <= len {
        return Ok(());
    }
    Err(Error::Corrupt(Corrupt {
        what: CorruptKind::OutOfRange,
        blob: None,
        offset: Some(range.start),
        detail: format!(
            "range {}..{} outside a blob of {len} bytes",
            range.start, range.end
        )
        .into(),
    }))
}

/// `b`, when it has exactly the length of `range`.
fn exact(b: Bytes, range: &Range<u64>) -> Result<Bytes> {
    let want = range.end - range.start;
    if u64::try_from(b.len()).ok() == Some(want) {
        return Ok(b);
    }
    Err(short(format!(
        "{} bytes for the range {}..{}",
        b.len(),
        range.start,
        range.end
    )))
}

/// A source answering something else than what was asked.
#[cold]
fn short(detail: impl Into<BoxError>) -> Error {
    Error::Storage(StorageError::of(StorageClass::ShortRead, "").with_source(detail))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::test_support::now;

    /// A blob over bytes, answering `try_get` for the ranges starting at an even offset only,
    /// and counting its calls; or answering a fixed batch.
    struct Test {
        bytes: Bytes,
        tries: AtomicUsize,
        gets: AtomicUsize,
        asked: std::sync::Mutex<Vec<Range<u64>>>,
        answer: Option<Vec<Bytes>>,
    }

    impl Test {
        fn new(bytes: &'static [u8]) -> Test {
            Test {
                bytes: Bytes::from_static(bytes),
                tries: AtomicUsize::new(0),
                gets: AtomicUsize::new(0),
                asked: Default::default(),
                answer: None,
            }
        }

        fn slice(&self, r: &Range<u64>) -> Bytes {
            self.bytes
                .slice(usize::try_from(r.start).unwrap()..usize::try_from(r.end).unwrap())
        }
    }

    impl Blob for Test {
        fn len(&self) -> u64 {
            u64::try_from(self.bytes.len()).unwrap()
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
            self.tries.fetch_add(1, Ordering::Relaxed);
            range.start.is_multiple_of(2).then(|| self.slice(&range))
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            _: Access,
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            self.gets.fetch_add(1, Ordering::Relaxed);
            self.asked.lock().unwrap().extend(ranges.iter().cloned());
            let out = match &self.answer {
                Some(a) => a.clone(),
                None => ranges.iter().map(|r| self.slice(r)).collect(),
            };
            Box::pin(std::future::ready(Ok(out)))
        }
    }

    const DATA: &[u8] = b"0123456789abcdef";

    /// A source whose batch of answers from memory has one answer too few or too many.
    struct Miscounted(Test, bool);

    impl Blob for Miscounted {
        fn len(&self) -> u64 {
            self.0.len()
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
            self.0.try_get(range)
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            why: Access,
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            self.0.get(ranges, why)
        }

        fn try_get_batch(&self, ranges: &[Range<u64>], _why: Access) -> Vec<Option<Bytes>> {
            let mut out: Vec<_> = ranges.iter().map(|r| self.0.try_get(r.clone())).collect();
            if self.1 {
                out.push(Some(Bytes::from_static(b"x")));
            } else {
                out.pop();
            }
            out
        }
    }

    /// A batch answered from memory with another count of answers than ranges is a short
    /// read, not a shorter or longer list.
    #[rstest::rstest]
    fn a_miscounted_batch_is_refused(#[values(false, true)] more: bool) {
        let b = Miscounted(Test::new(DATA), more);
        let got = now(read_many(&b, &[0..2, 2..4, 4..6], Access::Tiles));
        assert!(
            matches!(&got, Err(Error::Storage(e)) if e.class == StorageClass::ShortRead),
            "{got:?}"
        );
    }

    #[test]
    fn reads_and_their_futures_cross_threads() {
        fn send<T: Send>(_: &T) {}
        let b = Test::new(DATA);
        send(&read(&b, 0..1, Access::Metadata));
        send(&read_many(&b, &[], Access::Metadata));
    }

    /// Bytes in memory are answered by `try_get`, without a `get`.
    #[test]
    fn bytes_in_memory_need_no_get() {
        let b = Test::new(DATA);
        assert_eq!(now(read(&b, 2..6, Access::Tiles)).unwrap(), "2345");
        assert_eq!(b.gets.load(Ordering::Relaxed), 0);
    }

    /// Others take one `get`, which answers at once here.
    #[test]
    fn other_bytes_take_one_get() {
        let b = Test::new(DATA);
        assert_eq!(now(read(&b, 3..6, Access::Tiles)).unwrap(), "345");
        assert_eq!(b.gets.load(Ordering::Relaxed), 1);
    }

    /// A batch: `try_get` for each, one `get` for the rest, answers in the order asked.
    #[test]
    fn batches_fetch_what_memory_lacks_in_one_get() {
        let b = Test::new(DATA);
        let ranges = [0..2, 3..5, 4..4, 9..16, 7..8];
        let got = now(read_many(&b, &ranges, Access::Tiles)).unwrap();
        assert_eq!(got, ["01", "34", "", "9abcdef", "7"]);
        assert_eq!(b.gets.load(Ordering::Relaxed), 1);
        assert_eq!(*b.asked.lock().unwrap(), [3..5, 9..16, 7..8]);
        // all in memory: no get
        let b = Test::new(DATA);
        now(read_many(&b, &[0..2, 2..16], Access::Tiles)).unwrap();
        assert_eq!(b.gets.load(Ordering::Relaxed), 0);
        // nothing asked: nothing done
        let b = Test::new(DATA);
        assert!(now(read_many(&b, &[], Access::Tiles)).unwrap().is_empty());
        assert_eq!(b.tries.load(Ordering::Relaxed), 0);
        assert_eq!(b.gets.load(Ordering::Relaxed), 0);
    }

    /// Ranges outside the blob fail before any read.
    #[rstest::rstest]
    #[case::past_the_end(10..17)]
    #[case::reversed(Range { start: 5, end: 4 })]
    #[case::far(u64::MAX - 1..u64::MAX)]
    fn ranges_outside_the_blob_are_refused(#[case] r: Range<u64>) {
        let b = Test::new(DATA);
        for e in [
            now(read(&b, r.clone(), Access::Tiles)).unwrap_err(),
            now(read_many(&b, &[0..1, r.clone()], Access::Tiles)).unwrap_err(),
        ] {
            match e {
                Error::Corrupt(c) => {
                    assert_eq!((c.what, c.offset), (CorruptKind::OutOfRange, Some(r.start)))
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(b.tries.load(Ordering::Relaxed), 0);
        assert_eq!(b.gets.load(Ordering::Relaxed), 0);
    }

    /// A source answering short, long, or with another count of ranges: a storage error.
    #[rstest::rstest]
    #[case::short(vec![Bytes::from_static(b"34")])]
    #[case::long(vec![Bytes::from_static(b"3456")])]
    #[case::none(vec![])]
    #[case::two(vec![Bytes::from_static(b"345"), Bytes::from_static(b"345")])]
    fn wrong_answers_are_storage_errors(#[case] answer: Vec<Bytes>) {
        let b = Test {
            answer: Some(answer),
            ..Test::new(DATA)
        };
        for e in [
            now(read(&b, 3..6, Access::Tiles)).unwrap_err(),
            now(read_many(&b, &[0..2, 3..6], Access::Tiles)).unwrap_err(),
        ] {
            match e {
                Error::Storage(s) => assert_eq!(s.class, StorageClass::ShortRead),
                other => panic!("{other:?}"),
            }
        }
    }
}
