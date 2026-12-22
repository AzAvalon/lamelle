//! Damaged slides return errors, never panics: NDPI, VMS and VMU with a few bytes changed or a
//! file cut, opened and read at every level; and each step of an open failing in turn.

use std::{
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use bytes::Bytes;

use crate::{
    Location,
    api::Engine,
    core::io::{Access, Blob, BoxFut, Dir, Entry, MemDir, Version},
};

/// xorshift64*: the same cases on every run.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// `bytes` damaged: a few bytes changed in the first `head` bytes, or the file cut.
pub(crate) fn mutate(bytes: &[u8], head: usize, rng: &mut Rng) -> Vec<u8> {
    let mut b = bytes.to_vec();
    match rng.below(4) {
        0 => b.truncate(rng.below(b.len())),
        _ => {
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(head.min(b.len()));
                if let Some(v) = b.get_mut(i) {
                    *v = match rng.below(4) {
                        0 => 0,
                        1 => 0xff,
                        _ => rng.next() as u8,
                    };
                }
            }
        }
    }
    b
}

/// Opens `name` among `files` and reads a region of every level and every associated image;
/// an error anywhere is fine.
pub(crate) fn exercise(engine: &Engine, files: Vec<(String, Vec<u8>)>, name: &str) {
    let mut dir = MemDir::new();
    for (n, b) in files {
        dir = dir.with(&n, b).unwrap();
    }
    let Ok(s) = engine.open(Location::Dir(Arc::new(dir), name.to_string())) else {
        return;
    };
    let _ = s.properties().len();
    for (i, l) in s.levels().iter().enumerate() {
        let (x, y) = (l.width as i64 / 3, l.height as i64 / 3);
        let _ = s.read(crate::ReadRequest::at_level(i, x, y, 300, 200));
    }
    for a in s.associated().to_vec() {
        let _ = s.read_associated(&a.name);
    }
}

/// `cases` damaged copies of `files`, file `which(rng)` damaged in its first `head` bytes
/// each time: none panics.
pub(crate) fn run(files: &[(&str, Vec<u8>)], name: &str, head: usize, cases: usize, seed: u64) {
    let engine = Engine::builder().threads(2).build().unwrap();
    let mut rng = Rng(seed);
    let mut panics = Vec::new();
    for k in 0..cases {
        let at = rng.below(files.len());
        let damaged: Vec<(String, Vec<u8>)> = files
            .iter()
            .enumerate()
            .map(|(i, (n, b))| {
                let b = if i == at {
                    mutate(b, head, &mut rng)
                } else {
                    b.clone()
                };
                (n.to_string(), b)
            })
            .collect();
        if catch_unwind(AssertUnwindSafe(|| exercise(&engine, damaged, name))).is_err() {
            panics.push(k);
        }
    }
    assert!(
        panics.is_empty(),
        "{name}: cases {panics:?} panicked (seed {seed})"
    );
}

/// Each step of an open of `name` among `files` failing in turn (an open of a file, a listing,
/// an awaited read; every file read as a store reads, nothing at hand): no case panics, and a
/// failed open returns an error. Returns how many steps a clean open takes.
pub(crate) fn fail_each_step(files: &[(&str, Vec<u8>)], name: &str) -> usize {
    let engine = Engine::builder().threads(2).build().unwrap();
    let mut dir = MemDir::new();
    for (n, b) in files {
        dir = dir.with(n, b.clone()).unwrap();
    }
    let dir = Arc::new(dir);
    let open = |fail: usize| {
        let faulty = Arc::new(Faulty {
            inner: Arc::clone(&dir),
            steps: Arc::new(AtomicUsize::new(0)),
            fail,
            error: std::io::ErrorKind::Other,
        });
        let r = engine.open(Location::Dir(faulty.clone(), name.to_string()));
        (r.map(drop), faulty.steps.load(Ordering::SeqCst))
    };
    let (clean, steps) = open(usize::MAX);
    clean.unwrap();
    for k in 0..steps {
        let r = catch_unwind(AssertUnwindSafe(|| open(k).0));
        assert!(r.is_ok(), "{name}: step {k} of {steps} failing panicked");
    }
    steps
}

/// The opens of `name` among `files`, each with one step failing in turn (as
/// [`fail_each_step`]): what each returned, in step order.
pub(crate) fn open_each_step_failing(
    files: &[(&str, Vec<u8>)],
    name: &str,
) -> Vec<crate::Result<crate::api::Slide>> {
    open_each_step_failing_as(files, name, std::io::ErrorKind::Other)
}

/// [`open_each_step_failing`], the steps failing with an I/O error of kind `error`.
pub(crate) fn open_each_step_failing_as(
    files: &[(&str, Vec<u8>)],
    name: &str,
    error: std::io::ErrorKind,
) -> Vec<crate::Result<crate::api::Slide>> {
    let engine = Engine::builder().threads(2).build().unwrap();
    let mut dir = MemDir::new();
    for (n, b) in files {
        dir = dir.with(n, b.clone()).unwrap();
    }
    let dir = Arc::new(dir);
    let open = |fail: usize| {
        let faulty = Arc::new(Faulty {
            inner: Arc::clone(&dir),
            steps: Arc::new(AtomicUsize::new(0)),
            fail,
            error,
        });
        let r = engine.open(Location::Dir(faulty.clone(), name.to_string()));
        (r, faulty.steps.load(Ordering::SeqCst))
    };
    let (clean, steps) = open(usize::MAX);
    clean.unwrap();
    (0..steps).map(|k| open(k).0).collect()
}

/// Each step of the open of the slide `bytes`, a file named `name`, failing in turn: the open
/// fails for the storage, or gives every level and associated image the clean open does. One
/// it could not read is never left out, nor is a property. The storage fails for a while, then
/// refuses access (credentials that expire during the open).
pub(crate) fn faults_leave_nothing_out(name: &str, bytes: Vec<u8>) {
    let shape = |s: &crate::api::Slide| {
        let names: Vec<String> = s.associated().iter().map(|a| a.name.clone()).collect();
        (
            s.info().flavor,
            s.levels().len(),
            names,
            s.properties().clone(),
        )
    };
    let engine = Engine::builder().threads(2).build().unwrap();
    let dir = Arc::new(MemDir::new().with(name, bytes.clone()).unwrap());
    let clean = shape(&engine.open(Location::Dir(dir, name.to_string())).unwrap());
    for (error, kind) in [
        (std::io::ErrorKind::Other, crate::ErrorKind::Retryable),
        (
            std::io::ErrorKind::PermissionDenied,
            crate::ErrorKind::Caller,
        ),
    ] {
        let opens = open_each_step_failing_as(&[(name, bytes.clone())], name, error);
        assert!(opens.iter().any(Result::is_err), "{name}");
        for (k, r) in opens.iter().enumerate() {
            match r {
                Ok(s) => assert_eq!(shape(s), clean, "{name}: {error:?} at step {k}"),
                Err(e) => assert_eq!(e.kind(), kind, "{name}: {error:?} at step {k}: {e}"),
            }
        }
    }
}

/// A directory whose step `fail` (opens, listings and awaited reads, counted together) fails
/// with an I/O error of kind `error`; its files hold nothing at hand.
struct Faulty {
    inner: Arc<MemDir>,
    steps: Arc<AtomicUsize>,
    fail: usize,
    error: std::io::ErrorKind,
}

impl Faulty {
    fn step(steps: &AtomicUsize, fail: usize, error: std::io::ErrorKind) -> crate::Result<()> {
        if steps.fetch_add(1, Ordering::SeqCst) == fail {
            return Err(crate::Error::Io(std::io::Error::new(
                error,
                "an injected fault",
            )));
        }
        Ok(())
    }
}

impl Dir for Faulty {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<Arc<dyn Blob>>> {
        Box::pin(async move {
            Faulty::step(&self.steps, self.fail, self.error)?;
            let inner = self.inner.open(path).await?;
            let blob: Arc<dyn Blob> = Arc::new(FaultyBlob {
                inner,
                steps: Arc::clone(&self.steps),
                fail: self.fail,
                error: self.error,
            });
            Ok(blob)
        })
    }

    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, crate::Result<Vec<Entry>>> {
        Box::pin(async move {
            Faulty::step(&self.steps, self.fail, self.error)?;
            self.inner.list(path, max).await
        })
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, crate::Result<bool>> {
        self.inner.is_dir(path)
    }
}

struct FaultyBlob {
    inner: Arc<dyn Blob>,
    steps: Arc<AtomicUsize>,
    fail: usize,
    error: std::io::ErrorKind,
}

impl Blob for FaultyBlob {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn version(&self) -> Option<Version> {
        self.inner.version()
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
        why: Access,
    ) -> BoxFut<'a, crate::Result<Vec<Bytes>>> {
        Box::pin(async move {
            Faulty::step(&self.steps, self.fail, self.error)?;
            self.inner.get(ranges, why).await
        })
    }
}
