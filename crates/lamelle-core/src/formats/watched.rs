//! Files in memory for the tests of the drivers: one that keeps the reads asked of it, answered at
//! once as those of a mapped file or awaited as those of a store, one far longer than its bytes, and
//! a directory that keeps the files opened in it and may refuse to open them.

use std::{
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use bytes::Bytes;

use crate::{
    Error, Result,
    core::{
        cursor::saturating_usize,
        io::{Access, Advice, Blob, BoxFut, Dir, Entry, MemBlob, MemDir, Version},
        sync::lock,
    },
};

/// A file that keeps the reads and the advice it was given.
pub(crate) struct Watched {
    bytes: MemBlob,
    at_hand: bool,
    place: Option<&'static str>,
    reads: Mutex<Vec<(Access, Vec<Range<u64>>)>>,
    advice: Mutex<Vec<Advice>>,
    broken: AtomicBool,
}

impl Watched {
    /// `bytes`, all at hand (a mapped file), or none (a store, a file read with positional reads).
    pub fn new(bytes: MemBlob, at_hand: bool) -> Watched {
        Watched {
            bytes,
            at_hand,
            place: None,
            reads: Mutex::default(),
            advice: Mutex::default(),
            broken: AtomicBool::new(false),
        }
    }

    /// A file of a store.
    pub fn store(bytes: impl Into<Bytes>) -> Arc<Watched> {
        Arc::new(Watched::new(MemBlob::new(bytes), false))
    }

    /// The same file, at a URL.
    pub fn at(self, place: &'static str) -> Watched {
        Watched {
            place: Some(place),
            ..self
        }
    }

    /// The reads asked for `why` since the last call for it, the ranges of each; the others stay.
    /// One of bytes at hand that does not say why is a metadata read.
    pub fn reads(&self, why: Access) -> Vec<Vec<Range<u64>>> {
        let mut reads = lock(&self.reads);
        let (asked, others) = std::mem::take(&mut *reads)
            .into_iter()
            .partition(|r| r.0 == why);
        *reads = others;
        let asked: Vec<(Access, Vec<Range<u64>>)> = asked;
        asked.into_iter().map(|r| r.1).collect()
    }

    pub fn advice(&self) -> Vec<Advice> {
        lock(&self.advice).clone()
    }

    /// Every awaited read fails from now on.
    pub fn break_down(&self) {
        self.broken.store(true, Ordering::SeqCst);
    }
}

impl Blob for Watched {
    fn len(&self) -> u64 {
        self.bytes.len()
    }

    fn version(&self) -> Option<Version> {
        self.bytes.version()
    }

    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        self.try_get_batch(&[range], Access::Metadata).pop()?
    }

    fn try_get_batch(&self, ranges: &[Range<u64>], why: Access) -> Vec<Option<Bytes>> {
        if !self.at_hand {
            return vec![None; ranges.len()];
        }
        lock(&self.reads).push((why, ranges.to_vec()));
        self.bytes.try_get_batch(ranges, why)
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        lock(&self.reads).push((why, ranges.to_vec()));
        if self.broken.load(Ordering::SeqCst) {
            let down = std::io::Error::other("the network is down");
            return Box::pin(std::future::ready(Err(Error::Io(down))));
        }
        self.bytes.get(ranges, why)
    }

    fn place(&self) -> Option<String> {
        self.place.map(str::to_string)
    }

    fn advise(&self, advice: Advice) {
        lock(&self.advice).push(advice);
    }
}

/// A file of `len` bytes: `head`, then zeros. It hands out 512 MiB at most, so that a read of its
/// whole length fails instead of filling memory.
pub(crate) struct Sparse {
    head: Vec<u8>,
    len: u64,
    at_hand: bool,
    given: AtomicU64,
}

impl Sparse {
    pub fn new(head: Vec<u8>, len: u64, at_hand: bool) -> Arc<Sparse> {
        Arc::new(Sparse {
            head,
            len,
            at_hand,
            given: AtomicU64::new(0),
        })
    }

    /// The bytes handed out.
    pub fn given(&self) -> u64 {
        self.given.load(Ordering::Relaxed)
    }

    fn slice(&self, r: &Range<u64>) -> Option<Bytes> {
        let n = r.end.checked_sub(r.start)?;
        if r.end > self.len || self.given.fetch_add(n, Ordering::Relaxed) + n > 512 << 20 {
            return None;
        }
        let from = saturating_usize(r.start).min(self.head.len());
        let to = saturating_usize(r.end).min(self.head.len());
        let mut out = self.head[from..to].to_vec();
        out.resize(saturating_usize(n), 0);
        Some(out.into())
    }
}

impl Blob for Sparse {
    fn len(&self) -> u64 {
        self.len
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        self.at_hand.then(|| self.slice(&range))?
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        let past = || Error::not_found("a read of a sparse file past its end or its budget");
        let got = ranges.iter().map(|r| self.slice(r).ok_or_else(past));
        Box::pin(std::future::ready(got.collect()))
    }
}

/// What a [`WatchedDir`] answers to an open: the error to return for `path`, given how many times it
/// was opened before.
type Refuse = Box<dyn Fn(&str, usize) -> Option<Error> + Send + Sync>;

/// A directory that keeps the paths opened in it.
pub(crate) struct WatchedDir {
    files: MemDir,
    refuse: Refuse,
    opened: Mutex<Vec<String>>,
}

impl WatchedDir {
    pub fn new<N: AsRef<str>, B: Into<Bytes>>(
        files: impl IntoIterator<Item = (N, B)>,
    ) -> WatchedDir {
        let mut dir = MemDir::new();
        for (name, bytes) in files {
            dir = dir.with(name.as_ref(), bytes).unwrap();
        }
        WatchedDir {
            files: dir,
            refuse: Box::new(|_, _| None),
            opened: Mutex::default(),
        }
    }

    pub fn refusing(
        self,
        refuse: impl Fn(&str, usize) -> Option<Error> + Send + Sync + 'static,
    ) -> WatchedDir {
        WatchedDir {
            refuse: Box::new(refuse),
            ..self
        }
    }

    /// The paths opened that hold `part`, sorted, each once per open.
    pub fn opened(&self, part: &str) -> Vec<String> {
        let mut paths = lock(&self.opened).clone();
        paths.retain(|p| p.contains(part));
        paths.sort();
        paths
    }
}

impl Dir for WatchedDir {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
        let mut opened = lock(&self.opened);
        let before = opened.iter().filter(|p| *p == path).count();
        opened.push(path.to_string());
        drop(opened);
        match (self.refuse)(path, before) {
            Some(e) => Box::pin(std::future::ready(Err(e))),
            None => self.files.open(path),
        }
    }

    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
        self.files.list(path, max)
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<bool>> {
        self.files.is_dir(path)
    }
}
