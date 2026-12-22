//! The persistent record of an object's spans (`keep`): `<file>.spans` next to its bytes, a
//! header line, the object's key, then one `start end` line per span. A later disk tier on the
//! same directory starts with the spans recorded.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    io::{self, Read as _, Write as _},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use super::{
    files::{open_cache_file, open_local, options, own_files},
    mirror::{Mirror, read_lock},
    spans::Spans,
    tier::{Disk, warn},
};
use crate::core::sync::lock;

/// The spans file of a mirror kept across processes.
pub(super) struct Record {
    pub(super) path: PathBuf,
    pub(super) key: String,
    pub(super) dirty: AtomicBool,
    pub(super) written: Mutex<Instant>,
}

/// Spans are recorded at most this often: a process that dies loses the record of the bytes it
/// fetched in its last seconds, not the bytes recorded before.
pub(super) const FLUSH: Duration = Duration::from_secs(2);

/// First line of a spans file.
pub(super) const SPANS_HEADER: &str = "lamelle disk cache 1";

/// Largest spans file read: a line per span (about 20 bytes), a few KiB for most objects; an
/// object read in a million scattered pieces is 20 MiB.
const MAX_SPANS_FILE: u64 = 64 << 20;

/// An object of an earlier process (`keep`), or one closed in this one, not open now.
pub(super) struct Kept {
    pub(super) file: PathBuf,
    pub(super) spans: Spans,
    /// Its last use: an object of an earlier process comes before every object of this one. No
    /// two uses are the same, so it also tells one closing of an object from the next.
    pub(super) used: u64,
    /// Bytes were written since its spans were last recorded (`keep`).
    pub(super) unrecorded: bool,
}

/// The objects recorded in `dir`: every spans file whose object file is there with the size of
/// its key. The cache's other files (a file without a record, a record without its file, an
/// unreadable one, a record being written when its process died) are removed: their bytes cannot
/// be trusted. Files of other names are left alone. Their last uses are taken from `clock`,
/// oldest first.
pub(super) fn load_kept(dir: &Path, clock: &AtomicU64) -> HashMap<String, Kept> {
    let mut kept: Vec<(String, Kept, SystemTime)> = Vec::new();
    // the object files and spans files kept
    let mut files = HashSet::new();
    let entries = own_files(dir);
    for p in &entries {
        if p.extension().is_none_or(|e| e != "spans") {
            continue;
        }
        let file = p.with_extension("");
        if let Some((key, spans, mtime)) = read_spans(p, &file) {
            files.insert(file.clone());
            files.insert(p.clone());
            let k = Kept {
                file,
                spans,
                used: 0,
                unrecorded: false,
            };
            kept.push((key, k, mtime));
        }
    }
    for p in &entries {
        if !files.contains(p) {
            let _ = std::fs::remove_file(p);
        }
    }
    // oldest first: their last uses count up, below every use of this tier
    kept.sort_by_key(|(_, _, mtime)| *mtime);
    kept.into_iter()
        .map(|(key, mut k, _)| {
            k.used = clock.fetch_add(1, Ordering::Relaxed);
            (key, k)
        })
        .collect()
}

/// A spans file: (key, spans, time written), when it is well formed and its object file has the
/// size of its key.
fn read_spans(path: &Path, file: &Path) -> Option<(String, Spans, SystemTime)> {
    // no link followed, no FIFO waited on, and a whole record of a sane size, or none
    let mut text = String::new();
    open_local(path, false)
        .ok()?
        .take(MAX_SPANS_FILE + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_SPANS_FILE {
        return None;
    }
    let mut lines = text.lines();
    if lines.next()? != SPANS_HEADER {
        return None;
    }
    let key = lines.next()?.to_string();
    // keys of another shape (older records): the size is the second field from the end
    let len = key_len(&key).or_else(|| key.rsplit('#').nth(1)?.parse().ok())?;
    let object = std::fs::symlink_metadata(file).ok()?;
    if !object.is_file() || object.len() != len {
        return None;
    }
    let mut spans = Spans::default();
    for l in lines {
        let (a, b) = l.split_once(' ')?;
        let (a, b): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
        if a >= b || b > len {
            return None;
        }
        spans.add(a..b);
    }
    let mtime = std::fs::metadata(path).ok()?.modified().ok()?;
    Some((key, spans, mtime))
}

/// The identity of an object in the cache, one line of the spans file: every field escaped
/// (no line break) and the text ones prefixed by their length, so that no two objects share a
/// key whatever their names or ETags hold (a `#` in either).
pub(super) fn object_key(store: &str, path: &str, len: u64, etag: &str) -> String {
    let esc = |t: &str| {
        t.replace('\\', "\\\\")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    };
    let (store, path, etag) = (esc(store), esc(path), esc(etag));
    format!(
        "{}:{store}/{}:{path}#{len}#{}:{etag}",
        store.len(),
        path.len(),
        etag.len()
    )
}

/// The object size in a key of [`object_key`]: its text fields skipped by their lengths (an ETag
/// or a path may hold `#`).
fn key_len(key: &str) -> Option<u64> {
    // "<n>:<n bytes>": what follows
    fn field(s: &str) -> Option<&str> {
        let (n, rest) = s.split_once(':')?;
        rest.get(n.parse::<usize>().ok()?..)
    }
    let rest = field(key)?.strip_prefix('/')?;
    let rest = field(rest)?.strip_prefix('#')?;
    rest.split_once('#')?.0.parse().ok()
}

/// Writes the record of `spans`, the bytes on disk of the object `key`, to `tmp`: the caller
/// renames it to its place, whole.
fn write_record(tmp: &Path, key: &str, spans: &Spans) -> io::Result<()> {
    let mut text = format!("{SPANS_HEADER}\n{key}\n");
    for (a, b) in &spans.0 {
        // writing to a String cannot fail
        let _ = writeln!(text, "{a} {b}");
    }
    open_cache_file(options().create(true).truncate(true), tmp)?.write_all(text.as_bytes())
}

impl Disk {
    /// Records the spans of the closed objects (`keep`) written to since they were last
    /// recorded, the bytes first; begins no object past `deadline`, or without one once the tier
    /// is stopped. An object whose bytes cannot be put on the disk is dropped. On the flush
    /// thread, or once it has ended.
    pub(super) fn record_closed(&self, deadline: Option<Instant>) {
        if !self.owns_dir() {
            return;
        }
        let closed: Vec<(String, PathBuf, Spans, u64)> = lock(&self.kept)
            .iter()
            .filter(|(_, k)| k.unrecorded)
            .map(|(key, k)| (key.clone(), k.file.clone(), k.spans.clone(), k.used))
            .collect();
        for (key, file, spans, used) in closed {
            if deadline.map_or_else(|| self.is_stopped(), |d| Instant::now() >= d) {
                return;
            }
            let path = file.with_extension("spans");
            let tmp = path.with_extension("spans.tmp");
            let synced = open_cache_file(&options(), &file).and_then(|f| f.sync_data());
            #[cfg(test)]
            let synced = if self.faults.sync_fails.swap(false, Ordering::Relaxed) {
                Err(io::Error::other("told to fail"))
            } else {
                synced
            };
            let lost = synced.is_err();
            let written = synced.and_then(|()| write_record(&tmp, &key, &spans));
            #[cfg(test)]
            if let Some(hook) = lock(&self.faults.before_closed_lock).take() {
                hook();
            }
            // An eviction, and an object opened again, take it off the objects kept first, and
            // only then empty its file: while it is still there, closed that same time, its
            // spans are the file's. The lock is held across the rename to keep it so.
            let mut kept = lock(&self.kept);
            let Some(k) = kept.get_mut(&key).filter(|k| k.used == used) else {
                drop(kept);
                let _ = std::fs::remove_file(&tmp);
                continue;
            };
            // a failure is not tried again every second: the next process fetches the bytes again
            k.unrecorded = false;
            let recorded = written.and_then(|()| std::fs::rename(&tmp, &path));
            if lost {
                // A failed sync may leave bytes that never reach the disk, and the next one
                // would not tell: the object goes, with its earlier record.
                self.total.fetch_sub(k.spans.bytes(), Ordering::Relaxed);
                kept.remove(&key);
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_file(&file);
            }
            drop(kept);
            if let Err(e) = recorded {
                warn(format_args!(
                    "disk cache: cannot record {}: {e}",
                    path.display()
                ));
            }
        }
    }
}

impl Mirror {
    /// The spans whose bytes are on disk, and whether some listed spans are not (still with the
    /// disk writer). One snapshot under one lock: the spans and the bytes not written yet are
    /// read together, so a span a write adds meanwhile is either in both or in neither, and a
    /// span recorded is never one whose bytes are still in memory.
    pub(super) fn snapshot(&self) -> (Spans, bool) {
        let have = read_lock(&self.have);
        let unwritten = lock(&self.unwritten);
        let holes: Vec<Range<u64>> = unwritten
            .iter()
            .map(|(&o, (_, b))| o..o + b.len() as u64)
            .collect();
        (have.without(&holes), !holes.is_empty())
    }

    /// Records the spans on disk (`keep`), when some are not recorded yet and the last record is
    /// `age` old or older. The bytes reach the disk first: a span recorded is never one whose
    /// bytes a crash could lose.
    pub(super) fn flush(&self, age: Duration) {
        let Some(r) = &self.record else {
            return;
        };
        if !self.disk.owns_dir() {
            return;
        }
        // one thread records; the others go on
        let Ok(mut written) = r.written.try_lock() else {
            return;
        };
        if !r.dirty.load(Ordering::Relaxed) || written.elapsed() < age {
            return;
        }
        r.dirty.store(false, Ordering::Relaxed);
        // taken with the snapshot: an eviction that bumps it before the rename must not
        // resurrect a record of the truncated file
        let generation = self.generation.load(Ordering::Acquire);
        // the spans whose bytes are written (not those still with the disk writer), then synced
        let (spans, pending) = self.snapshot();
        if pending {
            // recorded again once they are written
            r.dirty.store(true, Ordering::Relaxed);
        }
        #[cfg(test)]
        if let Some(hook) = lock(&self.disk.faults.after_snapshot).take() {
            hook();
        }
        if let Err(e) = self.sync_file() {
            warn(format_args!(
                "disk cache: sync failed: {e}: the object is dropped"
            ));
            // The bytes may never reach the disk, and the next sync would not tell: none of
            // them is kept, nor recorded later.
            self.clear();
            *written = Instant::now();
            return;
        }
        let tmp = r.path.with_extension("spans.tmp");
        if self.generation.load(Ordering::Acquire) != generation {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        let recorded = write_record(&tmp, &r.key, &spans).and_then(|()| {
            // `clear` bumps the generation and removes the record under `file_io`. Held across
            // the last check and the rename, it keeps a cleared object's record from coming
            // back with spans of the truncated file. An eviction and a fetch writing bytes
            // (`Mirror::write`) wait for it; `has` and `try_get` take no `file_io`.
            #[cfg(test)]
            if let Some(hook) = lock(&self.disk.faults.before_record_lock).take() {
                hook();
            }
            let _io = lock(&self.file_io);
            if self.generation.load(Ordering::Acquire) != generation {
                let _ = std::fs::remove_file(&tmp);
                return Ok(());
            }
            #[cfg(test)]
            if let Some(hook) = lock(&self.disk.faults.before_rename).take() {
                hook();
            }
            std::fs::rename(&tmp, &r.path)
        });
        if let Err(e) = recorded {
            warn(format_args!(
                "disk cache: cannot record {}: {e}",
                r.path.display()
            ));
        }
        *written = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::File,
        sync::{Arc, mpsc},
    };

    use bytes::Bytes;
    use lamelle_testkit::slides::symlink_file;
    use rstest::rstest;

    use super::{
        super::{
            store::OnRuntime,
            tier::{Disk, DiskOptions},
        },
        *,
    };

    fn listed(s: &Spans) -> Vec<(u64, u64)> {
        s.listed()
    }

    /// A spans file is read whole from a regular file, not through a link, and not past its
    /// size limit; its object file is not a link either.
    #[test]
    fn spans_files_are_regular_whole_and_bounded() {
        let dir = std::env::temp_dir().join(format!("lamelle-spans-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (object, spans) = (dir.join("obj"), dir.join("obj.spans"));
        std::fs::write(&object, [0; 100]).unwrap();
        std::fs::write(&spans, format!("{SPANS_HEADER}\nk#100#e\n0 50\n")).unwrap();
        assert_eq!(read_spans(&spans, &object).unwrap().1.bytes(), 50);
        let link = dir.join("link.spans");
        if symlink_file(&spans, &link) {
            assert!(read_spans(&link, &object).is_none());
            let object_link = dir.join("objlink");
            assert!(symlink_file(&object, &object_link));
            assert!(read_spans(&spans, &object_link).is_none());
        }
        let f = File::create(dir.join("big.spans")).unwrap();
        f.set_len(MAX_SPANS_FILE + 1).unwrap();
        assert!(read_spans(&dir.join("big.spans"), &object).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn object_keys_cannot_be_forged_by_names() {
        // the same text once concatenated: a path holding `#len#etag`, an ETag holding `#`
        let a = object_key("s3://b", "p#10#E", 7, "F");
        let b = object_key("s3://b", "p", 10, "E#7#F");
        assert_ne!(a, b);
        // line breaks escaped, not merged with the characters they became before
        assert_ne!(
            object_key("s", "a\nb", 1, "e"),
            object_key("s", "a b", 1, "e")
        );
        assert!(!object_key("s", "a\nb\r", 1, "e\n").contains(['\n', '\r']));
    }

    /// A key's exact text: every field length-prefixed, the size between two `#`.
    #[rstest]
    #[case::plain("s3://b", "a/b", 7, "E", "6:s3://b/3:a/b#7#1:E")]
    #[case::empty_fields("", "", 0, "", "0:/0:#0#0:")]
    #[case::largest_size("s", "p", u64::MAX, "\"e\"", "1:s/1:p#18446744073709551615#3:\"e\"")]
    #[case::line_breaks("s", "a\nb", 1, "e\r", "1:s/4:a\\nb#1#3:e\\r")]
    #[case::backslash("s", "a\\nb", 1, "e", "1:s/5:a\\\\nb#1#1:e")]
    fn object_keys_are_exact(
        #[case] store: &str,
        #[case] path: &str,
        #[case] len: u64,
        #[case] etag: &str,
        #[case] key: &str,
    ) {
        assert_eq!(object_key(store, path, len, etag), key);
    }

    /// An escaped backslash and an escaped line break never give one key.
    #[test]
    fn escaped_line_breaks_and_backslashes_differ() {
        assert_ne!(
            object_key("s", "a\nb", 1, "e"),
            object_key("s", "a\\nb", 1, "e")
        );
        assert_ne!(
            object_key("s", "a\\", 1, "\\e"),
            object_key("s", "a", 1, "\\\\e")
        );
    }

    /// A spans file in `dir` named `name`, with an object file of `object_len` bytes next to it.
    fn spans_file(dir: &Path, name: &str, text: &str, object_len: u64) -> (PathBuf, PathBuf) {
        let (object, spans) = (dir.join(name), dir.join(format!("{name}.spans")));
        File::create(&object).unwrap().set_len(object_len).unwrap();
        std::fs::write(&spans, text).unwrap();
        (spans, object)
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lamelle-unit-spans-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Spans files as written, and as a crash or another writer may leave them.
    #[rstest]
    #[case::one_span("k#100#e\n0 50\n", 100, Some(("k#100#e", vec![(0, 50)])))]
    #[case::no_span("k#100#e\n", 100, Some(("k#100#e", vec![])))]
    #[case::no_trailing_line_break("k#100#e\n0 50", 100, Some(("k#100#e", vec![(0, 50)])))]
    #[case::crlf("k#100#e\r\n0 50\r\n", 100, Some(("k#100#e", vec![(0, 50)])))]
    #[case::overlapping_merged("k#100#e\n0 50\n40 60\n60 70\n", 100, Some(("k#100#e", vec![(0, 70)])))]
    #[case::unsorted("k#100#e\n80 90\n0 10\n", 100, Some(("k#100#e", vec![(0, 10), (80, 90)])))]
    #[case::whole_object("k#100#e\n0 100\n", 100, Some(("k#100#e", vec![(0, 100)])))]
    #[case::empty_object("k#0#e\n", 0, Some(("k#0#e", vec![])))]
    #[case::object_key_shape("1:s/1:p#100#1:e\n0 1\n", 100, Some(("1:s/1:p#100#1:e", vec![(0, 1)])))]
    #[case::past_the_object("k#100#e\n50 101\n", 100, None)]
    #[case::empty_span("k#100#e\n50 50\n", 100, None)]
    #[case::inverted_span("k#100#e\n60 50\n", 100, None)]
    #[case::negative("k#100#e\n-1 50\n", 100, None)]
    #[case::three_fields("k#100#e\n0 5 9\n", 100, None)]
    #[case::tab_separated("k#100#e\n0\t5\n", 100, None)]
    #[case::blank_line("k#100#e\n0 5\n\n6 9\n", 100, None)]
    #[case::too_large_number("k#100#e\n0 18446744073709551616\n", 100, None)]
    #[case::size_mismatch("k#99#e\n0 5\n", 100, None)]
    #[case::size_not_a_number("k#x#e\n", 100, None)]
    #[case::key_without_size("k\n", 100, None)]
    #[case::no_key("", 100, None)]
    fn spans_files_are_parsed_strictly(
        #[case] body: &str,
        #[case] object_len: u64,
        #[case] want: Option<(&str, Vec<(u64, u64)>)>,
    ) {
        let dir = scratch(&format!("{:016x}", fnv_of(body)));
        let (spans, object) =
            spans_file(&dir, "obj", &format!("{SPANS_HEADER}\n{body}"), object_len);
        let got = read_spans(&spans, &object).map(|(k, s, _)| (k, listed(&s)));
        assert_eq!(got, want.map(|(k, v)| (k.to_string(), v)), "{body:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn fnv_of(text: &str) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let mut h = DefaultHasher::new();
        text.hash(&mut h);
        h.finish()
    }

    /// Without the header, or with another version's, nothing is read.
    #[rstest]
    #[case::no_header("k#100#e\n0 50\n")]
    #[case::other_version("lamelle disk cache 2\nk#100#e\n0 50\n")]
    #[case::header_with_space("lamelle disk cache 1 \nk#100#e\n0 50\n")]
    #[case::empty_file("")]
    #[case::header_only("lamelle disk cache 1")]
    fn spans_files_need_their_header(#[case] text: &str) {
        let dir = scratch(&format!("h{:016x}", fnv_of(text)));
        let (spans, object) = spans_file(&dir, "obj", text, 100);
        assert!(read_spans(&spans, &object).is_none(), "{text:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Bytes that are not UTF-8 make the record unreadable, not a panic.
    #[test]
    fn spans_files_of_other_bytes_are_refused() {
        let dir = scratch("bytes");
        let (object, spans) = (dir.join("obj"), dir.join("obj.spans"));
        File::create(&object).unwrap().set_len(100).unwrap();
        let mut text = format!("{SPANS_HEADER}\nk#100#e\n").into_bytes();
        text.extend_from_slice(&[0xff, 0xfe, b' ', b'1', b'\n']);
        std::fs::write(&spans, text).unwrap();
        assert!(read_spans(&spans, &object).is_none());
        // a missing object file
        std::fs::write(&spans, format!("{SPANS_HEADER}\nk#100#e\n")).unwrap();
        assert!(read_spans(&spans, &dir.join("gone")).is_none());
        // the object is a directory
        std::fs::create_dir(dir.join("adir")).unwrap();
        assert!(read_spans(&spans, &dir.join("adir")).is_none());
        // the spans file is a directory
        assert!(read_spans(&dir.join("adir"), &object).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A spans file exactly at the size limit is still read; one byte more is not.
    #[test]
    fn spans_files_up_to_their_limit() {
        let dir = scratch("limit");
        let (object, spans) = (dir.join("obj"), dir.join("obj.spans"));
        File::create(&object).unwrap().set_len(100).unwrap();
        let limit = usize::try_from(MAX_SPANS_FILE).unwrap();
        // the key line padded to bring the file to the limit exactly
        let pad = limit - (SPANS_HEADER.len() + 1 + "k#100#e\n0 50\n".len());
        let mut text = Vec::with_capacity(limit + 1);
        text.extend_from_slice(format!("{SPANS_HEADER}\n").as_bytes());
        text.extend(std::iter::repeat_n(b'k', pad));
        text.extend_from_slice(b"k#100#e\n0 50\n");
        assert_eq!(text.len() as u64, MAX_SPANS_FILE);
        std::fs::write(&spans, &text).unwrap();
        let got = read_spans(&spans, &object).unwrap();
        assert_eq!((got.0.len(), listed(&got.1)), (pad + 7, vec![(0, 50)]));
        text.insert(SPANS_HEADER.len() + 1, b'k');
        std::fs::write(&spans, &text).unwrap();
        assert!(read_spans(&spans, &object).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The kept objects of a directory: valid records with their files; the cache's other files
    /// removed; files of other names left alone.
    #[test]
    fn load_kept_keeps_valid_records_only() {
        let dir = scratch("kept");
        let name = |i: u8| format!("{:032x}", u128::from(i) + 0xa000);
        let (good, wrong_size, no_record, bad_record) = (name(1), name(2), name(3), name(4));
        spans_file(
            &dir,
            &good,
            &format!("{SPANS_HEADER}\nkey#100#e\n0 10\n20 30\n"),
            100,
        );
        spans_file(
            &dir,
            &wrong_size,
            &format!("{SPANS_HEADER}\nkey2#5#e\n"),
            100,
        );
        File::create(dir.join(&no_record)).unwrap();
        spans_file(&dir, &bad_record, "garbage", 100);
        let orphan_record = format!("{}.spans", name(5));
        std::fs::write(
            dir.join(&orphan_record),
            format!("{SPANS_HEADER}\nkey5#0#e\n"),
        )
        .unwrap();
        let tmp = format!("{}.spans.tmp", name(6));
        std::fs::write(dir.join(&tmp), "x").unwrap();
        std::fs::write(dir.join("notes.txt"), "mine").unwrap();
        let kept = load_kept(&dir, &AtomicU64::new(0));
        assert_eq!(kept.len(), 1);
        let k = &kept["key#100#e"];
        assert_eq!(k.file, dir.join(&good));
        assert_eq!(listed(&k.spans), vec![(0, 10), (20, 30)]);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut want = vec![
            good.clone(),
            format!("{good}.spans"),
            "notes.txt".to_string(),
        ];
        want.sort();
        assert_eq!(left, want);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Records of a missing directory: none, and nothing created.
    #[test]
    fn load_kept_of_a_missing_directory() {
        let dir = std::env::temp_dir().join(format!("lamelle-unit-none-{}", std::process::id()));
        assert!(load_kept(&dir, &AtomicU64::new(0)).is_empty());
        assert!(own_files(&dir).is_empty());
        assert!(!dir.exists());
    }

    /// Waits until `done` holds, at most 10 s.
    fn wait_until(done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Records the spans of `m` now, whatever the time of its last record.
    fn flush_now(m: &Mirror) {
        let r = m.record.as_ref().unwrap();
        *lock(&r.written) = Instant::now().checked_sub(FLUSH).unwrap();
        m.flush(FLUSH);
    }

    /// A crash between the snapshot of the spans and the record written from it:
    /// bytes fetched meanwhile are handed to a writer that dies before they reach the disk.
    /// The next disk tier on the directory must not list them, or it would serve the holes of
    /// the sparse file as the object's bytes.
    #[test]
    fn a_crash_after_the_snapshot_records_no_unwritten_span() {
        let base = scratch("crash");
        let opts = || DiskOptions {
            dir: base.clone(),
            max_bytes: 1 << 30,
            keep: true,
        };
        let disk = Disk::with_faults(opts(), |f| f.no_flusher.store(true, Ordering::Relaxed));
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        m.write(0, &Bytes::from(vec![1u8; 100]));
        wait_until(|| disk.unwritten.load(Ordering::Relaxed) == 0);
        // the writer dies: what it is handed from now on never reaches the disk
        disk.faults.writer_dead.store(true, Ordering::Relaxed);
        let m2 = Arc::clone(&m);
        *lock(&disk.faults.after_snapshot) = Some(Box::new(move || {
            m2.write(100, &Bytes::from(vec![2u8; 100]));
        }));
        flush_now(&m);
        assert!(
            lock(&disk.faults.after_snapshot).is_none(),
            "the write ran after the snapshot"
        );
        // the bytes are listed and served from memory while the process lives
        assert_eq!(m.read(&(100..200)).unwrap(), vec![2u8; 100]);
        // the process dies here: nothing more is recorded. The dead writer drops the write it
        // was handed, which holds the mirror and through it the tier: once it has, the drops
        // below are the last, and the tier's directory lock goes with them, as a dying
        // process's does. Dropped while the writer still held the write, the tier outlived
        // `drop(disk)` and the next one found its directory busy, off (3 runs
        // in 1,400)
        wait_until(|| Arc::strong_count(&m) == 1);
        let gone = Arc::downgrade(&disk);
        drop(m);
        drop(disk);
        assert!(gone.upgrade().is_none(), "the tier outlived its handles");

        let disk = Disk::new(opts());
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        assert_eq!(m.read(&(0..100)).unwrap(), vec![1u8; 100], "recorded");
        assert!(
            !m.has(&(100..200)),
            "a span recorded whose bytes never reached the disk"
        );
        assert_eq!(m.read(&(0..200)), None);
        drop(m);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Where an eviction races a flush of the object's record.
    #[derive(Clone, Copy)]
    enum Race {
        /// After the record is written to its temporary file, before the flush takes the lock
        /// an eviction takes: the flush's check under that lock must see it.
        BeforeTheLock,
        /// Between that check and the rename, on another thread: the flush must hold the
        /// eviction off until the rename is done.
        BeforeTheRename,
    }

    /// An eviction racing a flush: the record the flush writes must not come back after the
    /// eviction removed it, or the next disk tier on the directory lists spans of the truncated
    /// file and serves its holes as the object's bytes.
    #[rstest]
    #[case::before_the_lock(Race::BeforeTheLock)]
    #[case::before_the_rename(Race::BeforeTheRename)]
    fn an_eviction_racing_a_flush_leaves_no_record_of_its_spans(#[case] race: Race) {
        let base = scratch(match race {
            Race::BeforeTheLock => "flush-evict-lock",
            Race::BeforeTheRename => "flush-evict-rename",
        });
        let opts = || DiskOptions {
            dir: base.clone(),
            max_bytes: 1 << 30,
            keep: true,
        };
        let disk = Disk::with_faults(opts(), |f| f.no_flusher.store(true, Ordering::Relaxed));
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        m.write(0, &Bytes::from(vec![5u8; 100]));
        wait_until(|| disk.unwritten.load(Ordering::Relaxed) == 0 && lock(&m.unwritten).is_empty());
        let (thread_tx, thread_rx) = mpsc::channel();
        let evicted = Arc::clone(&m);
        let hook: Box<dyn FnOnce() + Send> = Box::new(move || {
            let (done_tx, done_rx) = mpsc::channel();
            let evictor = std::thread::spawn(move || {
                evicted.clear();
                let _ = done_tx.send(());
            });
            // the eviction ends here unless the flush holds it off
            let _ = done_rx.recv_timeout(Duration::from_secs(1));
            thread_tx.send(evictor).unwrap();
        });
        match race {
            Race::BeforeTheLock => *lock(&disk.faults.before_record_lock) = Some(hook),
            Race::BeforeTheRename => *lock(&disk.faults.before_rename) = Some(hook),
        }
        flush_now(&m);
        let evictor = thread_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the hook ran");
        evictor.join().unwrap();
        assert!(!m.has(&(0..100)), "evicted");
        wait_until(|| Arc::strong_count(&m) == 1);
        let gone = Arc::downgrade(&disk);
        drop(m);
        drop(disk);
        assert!(gone.upgrade().is_none(), "the tier outlived its handles");

        let disk = Disk::new(opts());
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        assert!(
            !m.has(&(0..100)),
            "a record lists spans of the truncated file"
        );
        assert_eq!(m.read(&(0..100)), None);
        drop(m);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn kept_in(base: &Path) -> DiskOptions {
        DiskOptions {
            dir: base.to_path_buf(),
            max_bytes: 1 << 30,
            keep: true,
        }
    }

    /// An object whose file cannot be opened again is made anew, empty: the record of the old
    /// file goes with it. The next tier would list its spans over the holes of the new file.
    #[test]
    fn a_file_made_anew_leaves_no_older_record() {
        let base = scratch("anew");
        let disk = Disk::with_faults(kept_in(&base), |f| {
            f.no_flusher.store(true, Ordering::Relaxed);
        });
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        m.write(0, &Bytes::from(vec![5u8; 100]));
        wait_until(|| Arc::strong_count(&m) == 1);
        flush_now(&m);
        let (file, record) = (m.path.clone(), m.path.with_extension("spans"));
        assert!(record.exists(), "recorded");
        drop(m);
        std::fs::remove_file(&file).unwrap();
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        assert!(!m.has(&(0..1)), "its file made anew");
        assert!(!record.exists(), "the record of the old file is left");
        // the process dies: nothing more is recorded
        drop(m);
        drop(disk);
        let disk = Disk::new(kept_in(&base));
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        assert_eq!(m.read(&(0..100)), None, "holes served as bytes");
        drop(m);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The bytes written just before an object is closed and the tier dropped, well within the
    /// two seconds between two records, serve the next tier. The object is closed first, or
    /// opened again and closed without a write.
    #[rstest]
    #[case::closed_once(1)]
    #[case::closed_again(2)]
    fn the_last_bytes_are_recorded_when_the_tier_is_dropped(#[case] opens: usize) {
        let base = scratch(&format!("last-{opens}"));
        let disk = Disk::new(kept_in(&base));
        let started = Instant::now();
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        m.write(0, &Bytes::from(vec![5u8; 100]));
        wait_until(|| Arc::strong_count(&m) == 1);
        drop(m);
        for _ in 1..opens {
            drop(disk.object("s3://b", "slide", 1000, "E").unwrap());
        }
        drop(disk);
        assert!(started.elapsed() < FLUSH, "too slow to tell");
        let disk = Disk::new(kept_in(&base));
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        assert_eq!(m.read(&(0..100)).as_deref(), Some(&[5u8; 100][..]));
        drop(m);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The engine dropped while the flush thread records: the record is written once the drop
    /// returns, even if that thread held the last reference to the tier.
    #[test]
    fn the_drop_of_the_engine_waits_for_the_record_being_written() {
        let base = scratch("recording");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let disk = Disk::new(kept_in(&base));
        let (began, recording) = mpsc::channel();
        *lock(&disk.faults.after_snapshot) = Some(Box::new(move || {
            began.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
        }));
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        let record = m.path.with_extension("spans");
        let tier = OnRuntime::new(disk, rt.handle().clone());
        m.write(0, &Bytes::from(vec![5u8; 100]));
        recording.recv().unwrap();
        drop(m);
        drop(tier);
        assert!(record.exists(), "the drop returned before the record");
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The engine dropped while its last bytes wait for the disk writer, which then holds the
    /// last reference to the tier: they are recorded once the drop returns.
    #[test]
    fn the_drop_of_the_engine_waits_for_the_last_bytes() {
        let base = scratch("last-bytes");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let disk = Disk::new(kept_in(&base));
        *lock(&disk.faults.during_pwrite) = Some(Box::new(|| {
            std::thread::sleep(Duration::from_millis(300));
        }));
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        let (file, record) = (m.path.clone(), m.path.with_extension("spans"));
        let tier = OnRuntime::new(disk, rt.handle().clone());
        m.write(0, &Bytes::from(vec![5u8; 100]));
        drop(m);
        drop(tier);
        let (_, spans, _) = read_spans(&record, &file).expect("recorded");
        assert_eq!(listed(&spans), [(0, 100)]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Bytes whose sync failed may never reach the disk, and the next sync of the file does not
    /// tell: they are not recorded by it, for an object still open or closed.
    #[rstest]
    #[case::open(false)]
    #[case::closed(true)]
    fn bytes_whose_sync_failed_are_never_recorded(#[case] closed: bool) {
        let base = scratch(&format!("sync-{closed}"));
        let disk = Disk::with_faults(kept_in(&base), |f| {
            f.no_flusher.store(true, Ordering::Relaxed);
        });
        let written = |m: &Arc<Mirror>| wait_until(|| Arc::strong_count(m) == 1);
        let record_now = |m: Arc<Mirror>| {
            if closed {
                drop(m);
                disk.record_closed(None);
            } else {
                m.flush(Duration::ZERO);
            }
        };
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        m.write(0, &Bytes::from(vec![5u8; 100]));
        written(&m);
        disk.faults.sync_fails.store(true, Ordering::Relaxed);
        record_now(m);
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        m.write(500, &Bytes::from(vec![6u8; 100]));
        written(&m);
        let (file, record) = (m.path.clone(), m.path.with_extension("spans"));
        record_now(m);
        let (_, spans, _) = read_spans(&record, &file).unwrap();
        assert_eq!(listed(&spans), [(500, 600)]);
        assert_eq!(disk.stats().bytes_on_disk, 100);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The flush thread records a closed object while the tier lives: a process killed later
    /// leaves its bytes to the next one.
    #[test]
    fn a_closed_object_is_recorded_while_the_tier_lives() {
        let base = scratch("closed");
        let disk = Disk::new(kept_in(&base));
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        m.write(0, &Bytes::from(vec![5u8; 100]));
        wait_until(|| Arc::strong_count(&m) == 1);
        let (file, record) = (m.path.clone(), m.path.with_extension("spans"));
        drop(m);
        wait_until(|| record.exists());
        let (_, spans, _) = read_spans(&record, &file).unwrap();
        assert_eq!(listed(&spans), [(0, 100)]);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A closed object opened again and emptied while its record is being written: the record,
    /// of the spans it had, does not take its place, even once the object is closed again.
    #[test]
    fn a_closed_object_emptied_while_recorded_keeps_no_record() {
        let base = scratch("closed-race");
        let disk = Disk::with_faults(kept_in(&base), |f| {
            f.no_flusher.store(true, Ordering::Relaxed);
        });
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        m.write(0, &Bytes::from(vec![5u8; 100]));
        wait_until(|| Arc::strong_count(&m) == 1);
        let record = m.path.with_extension("spans");
        drop(m);
        let again = Arc::downgrade(&disk);
        *lock(&disk.faults.before_closed_lock) = Some(Box::new(move || {
            let disk = again.upgrade().unwrap();
            let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
            m.clear();
        }));
        disk.record_closed(None);
        assert!(
            lock(&disk.faults.before_closed_lock).is_none(),
            "the hook ran"
        );
        assert!(!record.exists(), "a record lists spans of the emptied file");
        assert!(!record.with_extension("spans.tmp").exists());
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Spans whose bytes were still with the disk writer when the spans were last recorded are
    /// recorded by the next flush once they are written, with no write in between: a process
    /// that ends then leaves them to the next one.
    #[test]
    fn spans_written_after_a_flush_are_recorded_by_the_next() {
        let base = scratch("late");
        let opts = || DiskOptions {
            dir: base.clone(),
            max_bytes: 1 << 30,
            keep: true,
        };
        // the writer drops what it is handed: the test writes it out, when it chooses
        let disk = Disk::with_faults(opts(), |f| {
            f.no_flusher.store(true, Ordering::Relaxed);
            f.writer_dead.store(true, Ordering::Relaxed);
        });
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        m.write(0, &Bytes::from(vec![3u8; 100]));
        // recorded while the bytes are with the writer: not listed
        flush_now(&m);
        let (seq, data) = lock(&m.unwritten).get(&0).cloned().unwrap();
        m.write_out(0, seq, &data);
        assert!(lock(&m.unwritten).is_empty(), "on disk now");
        flush_now(&m);
        // the dead writer drops the write it was handed, which holds the mirror and through it
        // the tier: the drops below must be the last, or the tier outlives `drop(disk)` and the
        // next one finds its directory busy, off (the race above: 1 run in
        // 2,000)
        wait_until(|| Arc::strong_count(&m) == 1);
        let gone = Arc::downgrade(&disk);
        drop(m);
        drop(disk);
        assert!(gone.upgrade().is_none(), "the tier outlived its handles");

        let disk = Disk::new(opts());
        let m = disk.object("s3://b", "slide", 1000, "E").unwrap();
        assert_eq!(
            m.read(&(0..100)),
            Some(Bytes::from(vec![3u8; 100])),
            "recorded once written"
        );
        drop(m);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Without a hook: writes race the snapshots of their object while the disk
    /// writer is dead, so every span written stays in memory, and no snapshot may list one. With
    /// the spans and the bytes in memory read under two locks (the bytes first,
    /// then the spans), a write falling between the two is listed.
    #[test]
    fn a_snapshot_never_lists_a_span_still_in_memory() {
        use std::sync::{
            Barrier,
            atomic::{AtomicBool, AtomicUsize},
        };
        let base = scratch("snapshot-race");
        let disk = Disk::with_faults(
            DiskOptions {
                dir: base.clone(),
                max_bytes: 1 << 30,
                keep: true,
            },
            |f| {
                f.no_flusher.store(true, Ordering::Relaxed);
                f.writer_dead.store(true, Ordering::Relaxed);
            },
        );
        const ROUNDS: usize = 16;
        const WRITES: u64 = 32;
        let objects: Vec<Arc<Mirror>> = (0..ROUNDS)
            .map(|i| {
                disk.object("s3://b", &format!("o{i}"), 2 * WRITES, "E")
                    .unwrap()
            })
            .collect();
        let (start, done) = (Barrier::new(2), AtomicUsize::new(0));
        let snapshots = AtomicUsize::new(0);
        let listed = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for m in &objects {
                    start.wait();
                    for k in 0..WRITES {
                        m.write(2 * k, &Bytes::from_static(&[7]));
                    }
                    done.fetch_add(1, Ordering::SeqCst);
                }
            });
            for (i, m) in objects.iter().enumerate() {
                start.wait();
                loop {
                    let finished = done.load(Ordering::SeqCst) > i;
                    let (spans, _) = m.snapshot();
                    snapshots.fetch_add(1, Ordering::Relaxed);
                    if !spans.listed().is_empty() {
                        listed.store(true, Ordering::Relaxed);
                    }
                    if finished {
                        break;
                    }
                    // the writes need the spans' lock too: a snapshot taken back to back with
                    // the last one would starve them
                    std::thread::yield_now();
                }
            }
        });
        assert!(
            !listed.load(Ordering::Relaxed),
            "a snapshot listed a span whose bytes never reached the disk"
        );
        assert!(snapshots.load(Ordering::Relaxed) >= ROUNDS);
        // every write is in memory, served from there
        assert!(objects[0].has(&(0..1)));
        drop(objects);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
