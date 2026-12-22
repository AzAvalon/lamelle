//! Bytes in memory as blobs and directories: for tests, fuzzing and the browser's dropped
//! files.

use std::{collections::BTreeMap, future::ready, ops::Range, sync::Arc};

use bytes::Bytes;

use super::{
    Access, Blob, BoxFut, Dir, Entry, Version,
    path::{jail, join, normalize},
};
use crate::core::error::{Corrupt, CorruptKind, Error, Result, corrupt};

/// A blob of bytes in memory. [`Blob::try_get`] answers every range within it; `get` answers
/// at once.
#[derive(Clone, Debug)]
pub struct MemBlob {
    bytes: Bytes,
    version: Option<Version>,
}

impl MemBlob {
    /// A blob of `bytes`, of no version: not cacheable across opens.
    pub fn new(bytes: impl Into<Bytes>) -> MemBlob {
        MemBlob {
            bytes: bytes.into(),
            version: None,
        }
    }

    /// The same blob, its bytes identified by `version`.
    pub fn with_version(self, version: Version) -> MemBlob {
        MemBlob {
            version: Some(version),
            ..self
        }
    }

    /// `range` of the bytes; `None` outside them.
    fn slice(&self, range: &Range<u64>) -> Option<Bytes> {
        let start = usize::try_from(range.start).ok()?;
        let end = usize::try_from(range.end).ok()?;
        (start <= end && end <= self.bytes.len()).then(|| self.bytes.slice(start..end))
    }
}

impl Blob for MemBlob {
    fn len(&self) -> u64 {
        u64::try_from(self.bytes.len()).unwrap_or(u64::MAX)
    }

    fn version(&self) -> Option<Version> {
        self.version.clone()
    }

    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        self.slice(&range)
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        let out = ranges
            .iter()
            .map(|r| {
                self.slice(r).ok_or_else(|| {
                    Error::Corrupt(Corrupt {
                        what: CorruptKind::OutOfRange,
                        blob: None,
                        offset: Some(r.start),
                        detail: format!(
                            "range {}..{} outside a blob of {} bytes",
                            r.start,
                            r.end,
                            self.bytes.len()
                        )
                        .into(),
                    })
                })
            })
            .collect();
        Box::pin(ready(out))
    }
}

/// A directory of blobs in memory, by `/`-separated path. Its subdirectories are the prefixes
/// of its paths.
#[derive(Clone, Default)]
pub struct MemDir {
    files: BTreeMap<String, Arc<dyn Blob>>,
}

impl std::fmt::Debug for MemDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.files.iter().map(|(p, b)| (p, b.len())))
            .finish()
    }
}

impl MemDir {
    /// A directory without files.
    #[must_use]
    pub fn new() -> MemDir {
        MemDir::default()
    }

    /// Adds `blob` at `path`, replacing any blob already there. A leading `./` or `/` is
    /// dropped and `\` separates like `/`: `"/slide/Data0000.dat"` is
    /// `"slide/Data0000.dat"`.
    ///
    /// # Errors
    ///
    /// `path` is empty, or a segment of it is empty, `.` or `..`.
    pub fn insert(&mut self, path: &str, blob: Arc<dyn Blob>) -> Result<()> {
        let path = normalize(path);
        if jail(&path)?.is_empty() {
            return Err(corrupt(CorruptKind::PathOutside, "a file of no name"));
        }
        self.files.insert(path, blob);
        Ok(())
    }

    /// The number of files.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether it holds no file.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The paths of the files, sorted.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// The path to open the slide among the files with, when it can be told: see
    /// [`slide_path`](crate::slide_path).
    #[must_use]
    pub fn slide_path(&self) -> Option<String> {
        slide_path(self.paths())
    }

    /// The same directory with `bytes` at `path`, as a [`MemBlob`].
    ///
    /// # Errors
    ///
    /// As [`MemDir::insert`].
    pub fn with(mut self, path: &str, bytes: impl Into<Bytes>) -> Result<MemDir> {
        self.insert(path, Arc::new(MemBlob::new(bytes)))?;
        Ok(self)
    }

    /// The paths below the directory `path` ("" for the top), each with its blob.
    fn below<'a>(&'a self, path: &'a str) -> impl Iterator<Item = (&'a str, &'a Arc<dyn Blob>)> {
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        self.files
            .range(prefix.clone()..)
            .take_while(move |(k, _)| k.starts_with(&prefix))
            .map(move |(k, b)| (&k[path.len() + usize::from(!path.is_empty())..], b))
    }

    fn list_now(&self, path: &str, max: usize) -> Result<Vec<Entry>> {
        jail(path)?;
        let mut out: Vec<Entry> = Vec::new();
        for (rest, blob) in self.below(path) {
            let entry = match rest.split_once('/') {
                // a file of a subdirectory: the subdirectory, once
                Some((dir, _)) => Entry {
                    path: join(path, dir),
                    len: 0,
                    is_dir: true,
                },
                None => Entry {
                    path: join(path, rest),
                    len: blob.len(),
                    is_dir: false,
                },
            };
            if out.last() == Some(&entry) {
                continue;
            }
            if out.len() == max {
                return Err(corrupt(
                    CorruptKind::OutOfRange,
                    format!("{path:?}: more than {max} entries"),
                ));
            }
            out.push(entry);
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }
}

/// The path to open a slide with among the paths of its files, when it can be told: the one
/// `.mrxs`, `.vms`, `.vmu` or `.vsi` (whose pixels are in the other files), else a file of a
/// known single-file extension, else the directory of the DICOM files (`""`: the top), else
/// the only file. For files a user picked, or a list of the objects of a slide.
///
/// ```
/// let paths = ["slide/Data0000.dat", "slide/Slidedat.ini", "slide.mrxs"];
/// assert_eq!(lamelle_core::slide_path(paths).as_deref(), Some("slide.mrxs"));
/// assert_eq!(lamelle_core::slide_path(["s/a.dcm", "s/b.dcm"]).as_deref(), Some("s"));
/// assert_eq!(lamelle_core::slide_path(["a.bin", "b.bin"]), None);
/// ```
pub fn slide_path<'a>(paths: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let paths: Vec<&str> = paths.into_iter().collect();
    let ext = |p: &str| {
        p.rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default()
    };
    let with = |exts: &[&str]| {
        paths
            .iter()
            .copied()
            .find(|p| exts.contains(&ext(p).as_str()))
    };
    // the index file of a slide of several files names the others
    if let Some(p) = with(&["mrxs", "vms", "vmu", "vsi"]) {
        return Some(p.into());
    }
    let single = [
        "svs", "tif", "tiff", "ndpi", "scn", "bif", "czi", "isyntax", "svslide", "avs", "kfb",
        "kfbf",
    ];
    if let Some(p) = with(&single) {
        return Some(p.into());
    }
    if let Some(p) = with(&["dcm"]) {
        return Some(p.rsplit_once('/').map_or("", |(d, _)| d).into());
    }
    match paths.as_slice() {
        [p] => Some((*p).into()),
        _ => None,
    }
}

/// Paths given to a `MemDir` are normalised: a
/// leading `/` or `./` dropped, `\` read as `/`; then jailed.
impl Dir for MemDir {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
        let path = normalize(path);
        let r = jail(&path).and_then(|p| {
            self.files
                .get(p)
                .cloned()
                .ok_or_else(|| Error::not_found(p))
        });
        Box::pin(ready(r))
    }

    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
        Box::pin(ready(self.list_now(&normalize(path), max)))
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<bool>> {
        let path = normalize(path);
        let r = jail(&path).map(|p| p.is_empty() || self.below(p).next().is_some());
        Box::pin(ready(r))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        task::{Context, Poll, Waker},
    };

    use super::*;
    use crate::core::{
        error::ErrorKind,
        io::{Advice, ProfileId, read, read_many},
    };

    /// The output of `f`, which completes on its first poll.
    fn now<F: Future>(f: F) -> F::Output {
        match pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("the future waited"),
        }
    }

    #[test]
    fn blobs_answer_every_range_within_them() {
        let b = MemBlob::new(&b"hello world"[..]);
        assert_eq!(b.len(), 11);
        assert_eq!(b.version(), None);
        assert_eq!(b.try_get(6..11).unwrap(), "world");
        assert_eq!(b.try_get(11..11).unwrap(), "");
        assert_eq!(b.try_get(6..12), None);
        assert_eq!(b.try_get(u64::MAX - 1..u64::MAX), None);
        let ranges = [0..5, 6..11, 3..3];
        let got = now(b.get(&ranges, Access::Tiles)).unwrap();
        assert_eq!(got, ["hello", "world", ""]);
        assert!(now(b.get(&[], Access::Tiles)).unwrap().is_empty());
        assert_eq!(now(read(&b, 0..5, Access::Metadata)).unwrap(), "hello");
        assert_eq!(
            now(read_many(&b, &[6..11, 0..1], Access::Metadata)).unwrap(),
            ["world", "h"]
        );
    }

    #[test]
    fn ranges_outside_a_blob_fail() {
        let b = MemBlob::new(vec![0u8; 8]);
        match now(b.get(&[0..1, 4..9], Access::Tiles)) {
            Err(Error::Corrupt(c)) => {
                assert_eq!((c.what, c.offset), (CorruptKind::OutOfRange, Some(4)));
                assert_eq!(c.detail, "range 4..9 outside a blob of 8 bytes");
            }
            other => panic!("{other:?}"),
        }
    }

    /// Advice is a hint: a blob in memory takes any and changes nothing.
    #[test]
    fn advice_changes_nothing() {
        let b = MemBlob::new(&b"abc"[..]);
        for a in [
            Advice::WillNeed(vec![0..1, 1..3]),
            Advice::Sequential,
            Advice::Profile(ProfileId(3)),
        ] {
            b.advise(a);
        }
        assert_eq!(b.try_get(0..3).unwrap(), "abc");
    }

    #[test]
    fn versions_are_kept() {
        let v = Version::Tag("v1".into());
        let b = MemBlob::new(vec![1, 2]).with_version(v.clone());
        assert_eq!(b.version(), Some(v));
    }

    fn dir() -> MemDir {
        MemDir::new()
            .with("slide.mrxs", vec![0u8; 3])
            .unwrap()
            .with("slide/Index.dat", vec![0u8; 5])
            .unwrap()
            .with("slide/Data0000.dat", vec![0u8; 7])
            .unwrap()
            .with("slide/sub/x", vec![0u8; 1])
            .unwrap()
            .with("slide/sub/y", vec![0u8; 1])
            .unwrap()
            .with("slide-other", vec![0u8; 2])
            .unwrap()
    }

    fn entry(path: &str, len: u64, is_dir: bool) -> Entry {
        Entry {
            path: path.into(),
            len,
            is_dir,
        }
    }

    #[test]
    fn files_open_by_path() {
        let d = dir();
        assert_eq!(now(d.open("slide/Index.dat")).unwrap().len(), 5);
        let e = now(d.open("slide/missing")).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::NotFound);
        assert_eq!(e.to_string(), "not found: slide/missing");
        // a directory is not a file
        assert_eq!(
            now(d.open("slide")).err().unwrap().kind(),
            ErrorKind::NotFound
        );
    }

    /// What is directly in a directory: files with their sizes, subdirectories once, sorted.
    #[rstest::rstest]
    #[case::top("", &[entry("slide", 0, true), entry("slide-other", 2, false), entry("slide.mrxs", 3, false)])]
    #[case::slide("slide", &[entry("slide/Data0000.dat", 7, false), entry("slide/Index.dat", 5, false), entry("slide/sub", 0, true)])]
    #[case::sub("slide/sub", &[entry("slide/sub/x", 1, false), entry("slide/sub/y", 1, false)])]
    #[case::missing("nothing", &[])]
    #[case::a_file("slide.mrxs", &[])]
    fn listings(#[case] path: &str, #[case] want: &[Entry]) {
        assert_eq!(now(dir().list(path, 100)).unwrap(), want);
        assert_eq!(now(dir().list(path, want.len())).unwrap(), want);
    }

    #[test]
    fn listings_stop_past_their_limit() {
        match now(dir().list("slide", 2)) {
            Err(Error::Corrupt(c)) => {
                assert_eq!(c.what, CorruptKind::OutOfRange);
                assert_eq!(c.detail, "\"slide\": more than 2 entries");
            }
            other => panic!("{other:?}"),
        }
    }

    #[rstest::rstest]
    #[case::top("", true)]
    #[case::slide("slide", true)]
    #[case::sub("slide/sub", true)]
    #[case::file("slide.mrxs", false)]
    #[case::missing("nothing", false)]
    #[case::prefix_of_a_name("slide-", false)]
    fn directories(#[case] path: &str, #[case] want: bool) {
        assert_eq!(now(dir().is_dir(path)).unwrap(), want);
    }

    /// Paths leaving the directory are refused by every call, and cannot be inserted (a leading
    /// `/` excepted).
    #[rstest::rstest]
    fn paths_outside_are_refused(
        #[values("../x", "/slide.mrxs", "slide//Index.dat", "slide/./Index.dat")] bad: &str,
    ) {
        let d = dir();
        let check = |e: Error| match e {
            Error::Corrupt(c) => assert_eq!(c.what, CorruptKind::PathOutside),
            other => panic!("{other:?}"),
        };
        // a leading `/` is dropped : the path is the file's
        match bad.strip_prefix('/') {
            Some(rel) => {
                assert!(now(d.open(bad)).is_ok());
                let m = MemDir::new().with(bad, vec![1]).unwrap();
                assert_eq!(m.paths().collect::<Vec<_>>(), [rel]);
            }
            None => {
                check(now(d.open(bad)).err().unwrap());
                check(now(d.list(bad, 10)).unwrap_err());
                check(now(d.is_dir(bad)).unwrap_err());
                check(MemDir::new().with(bad, vec![1]).err().unwrap());
            }
        }
        check(MemDir::new().with("", vec![1]).err().unwrap());
    }
}
