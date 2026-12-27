//! Open traces: what the open of a slide read, recorded and replayed by the next open, so that
//! its dependent requests go out together. They are kept in memory by the store (the last
//! [`MEMORY_KEPT`]), and with `StoreOptions::open_traces` in a directory, for every process
//! using it (the store adapter writes them there).
//!
//! * per object (keyed by back-end, key, size and entity tag): the byte ranges the open
//!   read, those it found in memory too (another open brought them, and a later one may find
//!   nothing there). The next open of the object starts fetching them right after its first
//!   request, and the parse's reads join those fetches;
//! * per slide (keyed by back-end and location), for slides of several objects (MRXS, DICOM,
//!   VMS): the objects the open opened. The next open opens them all at once before the
//!   format's parse asks for them.
//!
//! A trace only says what to fetch early: the bytes always come from the objects as they are
//! now, so a stale trace costs requests, never correctness. A trace is recorded by the blob
//! itself while its open's session lasts, not by the parsers: the ranges the open read, and
//! those it said it will need (`Advice::WillNeed`). A metadata range over 64 KiB is not
//! recorded: it is read exactly and kept nowhere, and a replay would fetch it as blocks. A range
//! found in memory is recorded only when a replay of those before it would not fetch all its
//! blocks: a long walk in short ranges adds one a block, and stays within [`MAX_TRACE_BYTES`].

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Write,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{blob::RemoteBlob, blocks::Blocks};
use crate::core::{
    error::Error,
    io::{Dir, METADATA_BLOCK_BYTES, Version},
    log,
    sync::lock,
};

/// Largest object trace kept: the bytes a replay fetches before the parse. An open reading more
/// is bound by bandwidth, not by its round trips (iSyntax reads 70 MiB of header): replayed as
/// block runs, it was slower than its own reads.
pub(super) const MAX_TRACE_BYTES: u64 = 32 << 20;

/// Traces kept in memory: the last ones saved, and their bytes with those of their keys. A trace
/// is a few KiB for most slides, and may be 1 MiB for one of thousands of objects.
const MEMORY_KEPT: usize = 4096;
const MEMORY_BYTES: usize = 16 << 20;

/// Objects a slide trace opens at most: as many as a slide's directory may list.
const MAX_STEPS: usize = 10_000;

/// Where traces are kept across processes: the store adapter's directory.
pub(crate) trait TraceFiles: Send + Sync {
    /// The lines of the trace of `key`, when the directory holds it.
    fn load(&self, key: &[&str]) -> Option<Vec<String>>;
    /// Saves the trace of `key`; a failure loses the trace only.
    fn save(&self, key: &[&str], body: &str);
}

/// The traces in memory.
#[derive(Default)]
struct Memory {
    of: HashMap<String, Arc<str>>,
    /// Their keys, in the order they were saved in.
    order: VecDeque<String>,
    /// Their bytes.
    bytes: usize,
}

impl Memory {
    /// Keeps `body` under `key`; the oldest leave until they are all within the limits.
    fn keep(&mut self, key: String, body: &str) {
        self.bytes += key.len() + body.len();
        match self.of.insert(key.clone(), body.into()) {
            Some(old) => self.bytes -= key.len() + old.len(),
            None => self.order.push_back(key),
        }
        while self.order.len() > MEMORY_KEPT || self.bytes > MEMORY_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.of.remove(&oldest) {
                self.bytes -= oldest.len() + old.len();
            }
        }
    }
}

/// The traces of one store.
pub(super) struct Traces {
    memory: Mutex<Memory>,
    files: Option<Arc<dyn TraceFiles>>,
}

/// A key in memory: each part prefixed by its length, so that no two keys meet whatever their
/// parts hold (spaces).
fn memory_key(key: &[&str]) -> String {
    let mut s = String::new();
    for p in key {
        // writing to a String cannot fail
        let _ = write!(s, "{}:{p}", p.len());
    }
    s
}

/// Sorted, merged ranges.
fn merged(mut v: Vec<(u64, u64)>) -> Vec<Range<u64>> {
    v.sort_unstable();
    let mut out: Vec<Range<u64>> = Vec::new();
    for (a, l) in v {
        let end = a.saturating_add(l);
        match out.last_mut() {
            Some(r) if a <= r.end => r.end = r.end.max(end),
            _ => out.push(a..end),
        }
    }
    out
}

impl Traces {
    pub(super) fn new(files: Option<Arc<dyn TraceFiles>>) -> Traces {
        Traces {
            memory: Mutex::default(),
            files,
        }
    }

    /// The lines of the trace of `key`: from memory, else from the directory.
    fn load(&self, key: &[&str]) -> Option<Vec<String>> {
        if let Some(body) = lock(&self.memory).of.get(&memory_key(key)) {
            return Some(body.lines().map(String::from).collect());
        }
        self.files.as_ref()?.load(key)
    }

    /// Saves the trace of `key`: in memory, and in the directory when there is one.
    fn save(&self, key: &[&str], body: String) {
        lock(&self.memory).keep(memory_key(key), &body);
        if let Some(files) = &self.files {
            files.save(key, &body);
        }
    }

    #[cfg(test)]
    pub(super) fn kept(&self) -> usize {
        lock(&self.memory).of.len()
    }
}

/// The ranges an object's open read: `Some` while its session records them.
#[derive(Default)]
pub(super) struct Recorder {
    on: AtomicBool,
    noted: Mutex<Option<Noted>>,
}

/// The ranges noted so far, and the blocks a replay of them fetches.
struct Noted {
    ranges: Vec<(u64, u64)>,
    /// How a replay cuts the object: as an open does before it knows the format.
    at: Blocks,
    blocks: HashSet<u64>,
}

impl Noted {
    fn add(&mut self, r: &Range<u64>) {
        let len = r.end - r.start;
        self.ranges.push((r.start, len));
        // with a longer one no trace is saved: its blocks, as many as a file asks for, are not listed
        if len <= MAX_TRACE_BYTES {
            self.blocks.extend(self.at.holding(r));
        }
    }
}

impl Recorder {
    /// Records the ranges of a read of `longest` bytes at most while the session records;
    /// ranges asked by a file's tables are not checked yet, so one ending past `u64::MAX` is
    /// dropped (no object holds it). A longer range is not recorded: a replay prefetches
    /// blocks, and a long metadata range is read exactly and kept nowhere. It is
    /// left out here, not at replay, where adjacent short reads come back merged into one long
    /// range ([`merged`]) whose blocks are wanted.
    pub(super) fn note(&self, ranges: &[Range<u64>], longest: u64) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        if let Some(noted) = lock(&self.noted).as_mut() {
            for r in ranges {
                if r.start < r.end && r.end - r.start <= longest {
                    noted.add(r);
                }
            }
        }
    }

    /// Records a range that a read found in memory, unless a replay fetches its blocks already.
    /// A long one is left out, as [`Self::note`] leaves a long metadata range out.
    pub(super) fn note_held(&self, r: &Range<u64>) {
        if !self.on.load(Ordering::Relaxed) || r.end.saturating_sub(r.start) > METADATA_BLOCK_BYTES
        {
            return;
        }
        if let Some(noted) = lock(&self.noted).as_mut()
            && !noted.at.holding(r).all(|k| noted.blocks.contains(&k))
        {
            noted.add(r);
        }
    }

    /// Starts recording the open of an object that a replay cuts as `at`.
    fn start(&self, at: Blocks) {
        *lock(&self.noted) = Some(Noted {
            ranges: Vec::new(),
            at,
            blocks: HashSet::new(),
        });
        self.on.store(true, Ordering::Relaxed);
    }

    fn stop(&self) -> Option<Vec<(u64, u64)>> {
        self.on.store(false, Ordering::Relaxed);
        lock(&self.noted).take().map(|noted| noted.ranges)
    }
}

/// The directory of an object named by a URL, the object's name in it, and the trace of the
/// open (`None` where nothing traces it).
pub(crate) type UrlDir = (Arc<dyn Dir>, String, Option<Arc<Session>>);

/// The open of one slide: records the objects it opens and the ranges each read, and hands
/// out those a replayed slide trace opened ahead of the parse.
pub(crate) struct Session {
    traces: Arc<Traces>,
    /// The back-end's name in trace keys (`scheme://bucket`, portable across processes).
    backend: String,
    location: String,
    open: AtomicBool,
    /// Objects opened, in order.
    steps: Mutex<Vec<String>>,
    /// The objects opened in this session that record their reads, with their trace keys.
    recording: Mutex<Vec<(Arc<RemoteBlob>, Vec<String>)>>,
    /// The steps of the slide trace replayed, when there was one.
    pub(super) replayed: Option<Vec<String>>,
    /// The objects the replay opened, until the parse asks for them.
    pub(super) preopened: Mutex<HashMap<String, Arc<RemoteBlob>>>,
    /// The timeout of the slide's own file in the replay, until the parse asks for that file.
    pub(super) unanswered: Mutex<Option<Error>>,
}

impl Session {
    /// The session of an open of `location` on the back-end named `backend`, with the slide
    /// trace to replay when the store has one.
    pub(super) fn new(traces: Arc<Traces>, backend: &str, location: &str) -> Session {
        let replayed = traces.load(&["slide", backend, location]).map(|lines| {
            lines
                .iter()
                .filter_map(|l| l.strip_prefix("open ").map(String::from))
                .take(MAX_STEPS)
                .collect::<Vec<_>>()
        });
        if let Some(r) = &replayed {
            log::debug!("{location}: open trace replayed, {} objects", r.len());
        }
        Session {
            traces,
            backend: backend.to_string(),
            location: location.to_string(),
            open: AtomicBool::new(true),
            steps: Mutex::new(Vec::new()),
            recording: Mutex::new(Vec::new()),
            replayed,
            preopened: Mutex::new(HashMap::new()),
            unanswered: Mutex::new(None),
        }
    }

    /// Records that the parse opened `path`.
    pub(super) fn step(&self, path: &str) {
        if self.open.load(Ordering::Relaxed) {
            let mut steps = lock(&self.steps);
            if !steps.iter().any(|p| p == path) {
                steps.push(path.to_string());
            }
        }
    }

    /// For an object opened in this session: the ranges to replay when it has a trace; without
    /// one, the object records the ranges its open reads.
    pub(super) fn object(
        &self,
        blob: &Arc<RemoteBlob>,
        key: &str,
        len: u64,
        version: Option<&Version>,
    ) -> Option<Vec<Range<u64>>> {
        if !self.open.load(Ordering::Relaxed) {
            return None;
        }
        let etag = match version {
            Some(Version::Object { etag, .. }) => etag.as_ref(),
            _ => "-",
        };
        let len_s = len.to_string();
        let trace_key: [&str; 5] = ["object", &self.backend, key, &len_s, etag];
        if let Some(lines) = self.traces.load(&trace_key) {
            // as many bytes as a trace is saved with: a trace file written by hand (any
            // process may write the directory) does not make the replay fetch the object whole
            let mut total = 0u64;
            let ranges = lines
                .iter()
                .filter_map(|l| {
                    let (a, b) = l.split_once(' ')?;
                    let (a, b): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
                    // ranges inside the object only (a damaged trace costs nothing)
                    let end = a.checked_add(b).filter(|&end| b > 0 && end <= len)?;
                    Some(a..end)
                })
                .take_while(|r| {
                    total = total.saturating_add(r.end - r.start);
                    total <= MAX_TRACE_BYTES
                })
                .collect();
            return Some(ranges);
        }
        blob.trace.start(blob.blocks());
        lock(&self.recording).push((
            Arc::clone(blob),
            trace_key.iter().map(|s| s.to_string()).collect(),
        ));
        None
    }

    /// The open is over: saves the traces recorded (only when `ok`), stops recording, and drops
    /// what the replay opened for nothing.
    pub(crate) fn finish(&self, ok: bool) {
        if !self.open.swap(false, Ordering::Relaxed) {
            return;
        }
        // taken out first: the loop's temporaries, the lock among them, live as long as it
        let recording = std::mem::take(&mut *lock(&self.recording));
        for (blob, key) in recording {
            let Some(ranges) = blob.trace.stop() else {
                continue;
            };
            let ranges = merged(ranges);
            let total: u64 = ranges.iter().map(|r| r.end - r.start).sum();
            if ok && total <= MAX_TRACE_BYTES {
                let mut body = String::new();
                for r in &ranges {
                    let _ = writeln!(body, "{} {}", r.start, r.end - r.start);
                }
                let parts: Vec<&str> = key.iter().map(String::as_str).collect();
                self.traces.save(&parts, body);
            }
        }
        let steps = std::mem::take(&mut *lock(&self.steps));
        // one object opened: its object trace is enough
        if ok && steps.len() > 1 && self.replayed.as_ref() != Some(&steps) {
            let mut body = String::new();
            for p in &steps {
                let _ = writeln!(body, "open {p}");
            }
            self.traces
                .save(&["slide", &self.backend, &self.location], body);
        }
        lock(&self.preopened).clear();
    }
}

impl Drop for Session {
    /// A session given up (its open failed or was dropped) saves nothing.
    fn drop(&mut self) {
        self.finish(false);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use rstest::rstest;

    use super::*;
    use crate::{
        core::{
            io::{Access, read, read_many},
            task::block_on,
        },
        store::{
            backend::Remote,
            mem::{Rig, pattern},
        },
    };

    /// Trace files kept in memory, as a store adapter's directory keeps them, and the saves
    /// made.
    #[derive(Default)]
    struct Files {
        kept: Mutex<HashMap<String, String>>,
        saves: AtomicUsize,
    }

    impl Files {
        /// A trace file another process left.
        fn put(&self, key: &[&str], body: &str) {
            lock(&self.kept).insert(memory_key(key), body.to_string());
        }

        fn body(&self, key: &[&str]) -> Option<String> {
            lock(&self.kept).get(&memory_key(key)).cloned()
        }

        fn saves(&self) -> usize {
            self.saves.load(Ordering::Relaxed)
        }
    }

    impl TraceFiles for Files {
        fn load(&self, key: &[&str]) -> Option<Vec<String>> {
            self.body(key)
                .map(|b| b.lines().map(String::from).collect())
        }

        fn save(&self, key: &[&str], body: &str) {
            self.saves.fetch_add(1, Ordering::Relaxed);
            self.put(key, body);
        }
    }

    #[rstest]
    #[case::apart(vec![(10, 5), (0, 5)], vec![0..5, 10..15])]
    #[case::touching(vec![(0, 5), (5, 5)], vec![0..10])]
    #[case::inside(vec![(0, 10), (2, 3)], vec![0..10])]
    #[case::overlapping(vec![(0, 6), (4, 6)], vec![0..10])]
    #[case::at_the_top(vec![(u64::MAX - 1, 5)], vec![u64::MAX - 1..u64::MAX])]
    #[case::mixed(vec![(100, 10), (0, 50), (40, 20), (110, 5), (200, 1)], vec![0..60, 100..115, 200..201])]
    #[case::none(vec![], vec![])]
    // a gap of one byte: two ranges
    #[case::one_byte_apart(vec![(0, 10), (11, 1)], vec![0..10, 11..12])]
    #[case::duplicates(vec![(7, 3), (7, 3), (7, 3)], vec![7..10])]
    #[case::same_start_longer_last(vec![(5, 1), (5, 10)], vec![5..15])]
    // two ranges a file's table asks past the end of the address space: saturated, then merged
    #[case::two_past_the_space(vec![(u64::MAX - 5, 10), (u64::MAX - 1, 10)], vec![u64::MAX - 5..u64::MAX])]
    fn ranges_merge(#[case] v: Vec<(u64, u64)>, #[case] want: Vec<Range<u64>>) {
        assert_eq!(merged(v), want);
    }

    /// The ranges the open of an object of `len` bytes replays when its trace holds `body`.
    fn replayed_ranges(body: &str, len: u64) -> Option<Vec<Range<u64>>> {
        let rig = Rig::new();
        rig.mem.put("a", pattern(100));
        let blob = rig.open("a");
        let traces = Arc::new(Traces::new(None));
        traces.save(
            &["object", "mem://x", "a", &len.to_string(), "-"],
            body.to_string(),
        );
        let s = Session::new(traces, "mem://x", "s");
        s.object(&blob, "a", len, None)
    }

    /// Object traces as another process may have left them: only ranges inside the object, and
    /// none empty.
    #[rstest]
    #[case::kept("0 10\n90 10\n", vec![0..10, 90..100])]
    #[case::empty_range("5 0\n0 1\n", vec![0..1])]
    #[case::past_the_object("90 11\n0 1\n", vec![0..1])]
    #[case::starts_at_the_end("100 1\n", vec![])]
    #[case::wraps_the_space("18446744073709551615 2\n1 1\n", vec![1..2])]
    #[case::not_numbers("a b\n-1 5\n+2 3\n", vec![2..5])]
    #[case::three_fields("0 1 2\n", vec![])]
    #[case::no_space("010\n", vec![])]
    #[case::blank("\n\n", vec![])]
    #[case::too_large_number("0 18446744073709551616\n", vec![])]
    fn object_traces_keep_ranges_inside_the_object(
        #[case] body: &str,
        #[case] want: Vec<Range<u64>>,
    ) {
        assert_eq!(replayed_ranges(body, 100), Some(want));
    }

    /// A trace listing more than `MAX_TRACE_BYTES`: the ranges up to the limit, none after the
    /// first one past it (even small ones that would fit).
    #[rstest]
    #[case::full(0)]
    #[case::one_byte_short(1)]
    fn object_traces_stop_at_their_byte_limit(#[case] short: u64) {
        let half = MAX_TRACE_BYTES / 2;
        let body = format!(
            "0 {half}\n{half} {}\n{} 2\n{} 1\n",
            half - short,
            2 * half,
            3 * half
        );
        assert_eq!(
            replayed_ranges(&body, 1 << 40),
            Some(vec![0..half, half..2 * half - short])
        );
    }

    /// Slide traces: `open` lines only, the others skipped; a path keeps its spaces. The
    /// replay then holds the objects that exist, until the parse asks for them.
    #[test]
    fn slide_traces_parse_their_steps() {
        let rig = Rig::new();
        rig.mem.put("s/a", pattern(1000));
        rig.mem.put("s/b", pattern(1000));
        let files = Arc::new(Files::default());
        files.put(
            &["slide", "mem://x", "s/slide"],
            "open a\nread b\nfetch x\nopen\nopen  space\nOPEN a\nopen gone\nopen b\n",
        );
        rig.store.set_trace_files(files);
        let backend = Remote::Handed(rig.mem.clone());
        let (dir, s) = rig.store.traced_dir(backend, "mem://x", "s", "s/slide");
        assert_eq!(
            s.replayed.as_deref(),
            Some(&["a", " space", "gone", "b"].map(String::from)[..])
        );
        block_on(dir.open("a")).unwrap();
        let pre: Vec<String> = lock(&s.preopened).keys().cloned().collect();
        assert_eq!(pre, ["b"]);
        s.finish(false);
    }

    /// A slide trace replays `MAX_STEPS` objects at most.
    #[test]
    fn slide_traces_stop_at_their_step_limit() {
        let traces = Arc::new(Traces::new(None));
        let body: String = (0..=MAX_STEPS).map(|i| format!("open o{i}\n")).collect();
        traces.save(&["slide", "mem://x", "s"], body);
        let s = Session::new(traces, "mem://x", "s");
        let steps = s.replayed.clone().unwrap();
        assert_eq!(steps.len(), MAX_STEPS);
        assert_eq!(steps.last().unwrap(), &format!("o{}", MAX_STEPS - 1));
    }

    /// A slide trace of the objects the open opened: each once, in the order first opened,
    /// saved only when `ok` and when more than one object was opened. A finished session
    /// records nothing more, and a second finish saves nothing.
    #[rstest]
    #[case::two_opens(&["a", "b"], true, Some("open a\nopen b\n"))]
    #[case::one_open(&["a"], true, None)]
    #[case::repeated(&["b", "a", "b", "a"], true, Some("open b\nopen a\n"))]
    #[case::failed(&["a", "b"], false, None)]
    fn slide_traces_record_each_step_once(
        #[case] steps: &[&str],
        #[case] ok: bool,
        #[case] saved: Option<&str>,
    ) {
        let rig = Rig::new();
        rig.mem.put("s/a", pattern(1000));
        rig.mem.put("s/b", pattern(1000));
        let files = Arc::new(Files::default());
        rig.store.set_trace_files(files.clone());
        let backend = Remote::Handed(rig.mem.clone());
        let (dir, s) = rig.store.traced_dir(backend, "mem://x", "s", "s/slide");
        for p in steps {
            block_on(dir.open(p)).unwrap();
        }
        s.finish(ok);
        assert_eq!(
            files.body(&["slide", "mem://x", "s/slide"]).as_deref(),
            saved
        );
        let saves = files.saves();
        block_on(dir.open("a")).unwrap();
        block_on(dir.open("b")).unwrap();
        assert!(lock(&s.steps).is_empty(), "finished: no step recorded");
        s.finish(true);
        assert_eq!(files.saves(), saves, "a second finish saves nothing");
    }

    /// Keys of parts holding spaces stay apart; the same parts are the same key.
    #[test]
    fn memory_keys_tell_parts_apart() {
        assert_ne!(memory_key(&["a b", "c"]), memory_key(&["a", "b c"]));
        assert_eq!(memory_key(&["x", "y"]), memory_key(&["x", "y"]));
    }

    /// Memory keeps the last `MEMORY_KEPT` traces.
    #[test]
    fn memory_keeps_the_last_traces() {
        let t = Traces::new(None);
        for i in 0..MEMORY_KEPT + 10 {
            t.save(&["k", &i.to_string()], format!("{i}"));
        }
        assert_eq!(t.kept(), MEMORY_KEPT);
        assert!(t.load(&["k", "0"]).is_none());
        assert_eq!(
            t.load(&["k", &(MEMORY_KEPT + 9).to_string()]),
            Some(vec![(MEMORY_KEPT + 9).to_string()])
        );
    }

    /// However long they are, the traces in memory hold no more than `MEMORY_BYTES`: the last ones
    /// stay, and one saved again counts once.
    #[test]
    fn memory_keeps_a_bounded_number_of_bytes() {
        let t = Traces::new(None);
        let body = "x".repeat(MEMORY_BYTES / 4);
        let key = |i: u32| i.to_string();
        for i in 0..3 {
            t.save(&[&key(i)], "short".into());
            t.save(&[&key(i)], body.clone());
        }
        assert_eq!(t.kept(), 3);
        for i in 3..10 {
            t.save(&[&key(i)], body.clone());
            assert_eq!(t.kept(), 3);
            assert!(t.load(&[&key(i)]).is_some());
            let memory = lock(&t.memory);
            let bytes: usize = memory.of.iter().map(|(k, b)| k.len() + b.len()).sum();
            assert_eq!(memory.bytes, bytes);
        }
        t.save(&["long"], "x".repeat(MEMORY_BYTES));
        assert_eq!((t.kept(), lock(&t.memory).bytes), (0, 0));
    }

    /// A slide of several objects: the next open opens them all at once at its first open, and
    /// the parse's later opens take them without a request; each object's trace is replayed.
    /// The first open saves the slide trace and one per object; the replayed one, nothing new.
    #[test]
    fn a_slide_trace_opens_every_object_at_once() {
        let rig = Rig::new();
        rig.mem.put("s/a", pattern(1000));
        rig.mem.put("s/b", pattern(3 << 20));
        let files = Arc::new(Files::default());
        rig.store.set_trace_files(files.clone());
        let backend = Remote::Handed(rig.mem.clone());
        let session = |rig: &Rig| rig.store.traced_dir(backend.clone(), "mem://x", "s", "s");
        let (dir, s) = session(&rig);
        block_on(dir.open("a")).unwrap();
        let b = block_on(dir.open("b")).unwrap();
        block_on(b.get(&[(2 << 20) + 5..(2 << 20) + 50], Access::Metadata)).unwrap();
        s.finish(true);
        assert_eq!(files.saves(), 3, "the slide trace and one per object");
        rig.store.clear();
        let (dir, s) = session(&rig);
        assert_eq!(s.replayed, Some(vec!["a".to_string(), "b".to_string()]));
        let opens = rig.mem.opens();
        block_on(dir.open("a")).unwrap();
        assert_eq!(rig.mem.opens() - opens, 2, "both objects at the first open");
        let gets = rig.mem.gets();
        let b = block_on(dir.open("b")).unwrap();
        assert_eq!(
            rig.mem.opens() - opens,
            2,
            "the second taken from the replay"
        );
        // b's trace was replayed when the replay opened it: its block is cached already
        assert!(b.try_get((2 << 20) + 5..(2 << 20) + 50).is_some());
        assert_eq!(rig.mem.gets(), gets);
        s.finish(true);
        assert_eq!(
            files.saves(),
            3,
            "nothing new to save after a replayed open"
        );
    }

    /// A session that ends without `finish` (its open failed or was dropped) saves nothing.
    #[test]
    fn a_dropped_session_saves_nothing() {
        let rig = Rig::new();
        rig.mem.put("s/a", pattern(1000));
        rig.mem.put("s/b", pattern(1000));
        let backend = Remote::Handed(rig.mem.clone());
        let (dir, s) = rig.store.traced_dir(backend.clone(), "mem://x", "s", "s");
        block_on(dir.open("a")).unwrap();
        block_on(dir.open("b")).unwrap();
        drop((dir, s));
        let (_, s) = rig.store.traced_dir(backend, "mem://x", "s", "s");
        assert_eq!(s.replayed, None);
    }

    /// An open that finds in memory what another open brought there, one under way beside it or one
    /// that failed, records it as if it had fetched it: its trace, saved last, replays all of it.
    /// A long range is left out, as when it is fetched.
    #[rstest]
    fn a_trace_holds_what_was_found_in_memory(#[values(true, false)] other_ends_well: bool) {
        const MIB: u64 = 1 << 20;
        let rig = Rig::new();
        rig.mem.put("s/a", pattern(6 << 20));
        let session = || {
            let backend = Remote::Handed(rig.mem.clone());
            let (dir, session) = rig.store.traced_dir(backend, "mem://x", "s", "s");
            (block_on(dir.open("a")).unwrap(), session)
        };
        let short = [MIB..MIB + 50, 2 * MIB..2 * MIB + 50, 3 * MIB..3 * MIB + 50];
        let long = 4 * MIB..4 * MIB + METADATA_BLOCK_BYTES + 1;
        let opens = [session(), session()];
        // the block that holds the long range too
        let of_long = 4 * MIB..4 * MIB + 1;
        block_on(read(&*rig.open("s/a"), of_long, Access::Metadata)).unwrap();
        let mut gets = Vec::new();
        for ((blob, session), ok) in opens.into_iter().zip([other_ends_well, true]) {
            block_on(read(&*blob, short[0].clone(), Access::Metadata)).unwrap();
            block_on(read_many(&*blob, &short[1..], Access::Metadata)).unwrap();
            block_on(read(&*blob, long.clone(), Access::Metadata)).unwrap();
            gets.push(rig.mem.gets());
            session.finish(ok);
        }
        assert_eq!(
            gets[0], gets[1],
            "the second open found all of it in memory"
        );
        rig.store.clear();
        let (blob, _session) = session();
        for r in short {
            assert!(blob.try_get(r.clone()).is_some(), "{r:?} is not replayed");
        }
        assert!(blob.try_get(long).is_none(), "a long range is replayed");
    }

    /// An open that walks 40 MiB in ranges of 64 KiB, most of them found in the block that the one
    /// before them brought, has a trace, and the next open fetches all of it.
    #[test]
    fn a_long_walk_in_short_ranges_is_replayed() {
        const MIB: u64 = 1 << 20;
        let walk = MIB..41 * MIB;
        let rig = Rig::new();
        rig.mem.put("s/a", pattern(42 << 20));
        let open = || {
            let backend = Remote::Handed(rig.mem.clone());
            let (dir, session) = rig.store.traced_dir(backend, "mem://x", "s", "s");
            (block_on(dir.open("a")).unwrap(), session)
        };
        let (blob, session) = open();
        for start in walk.clone().step_by(64 << 10) {
            let window = start..start + (64 << 10);
            block_on(read(&*blob, window, Access::Metadata)).unwrap();
        }
        session.finish(true);
        rig.store.clear();
        let before = rig.mem.bytes();
        let _replayed = open();
        assert!(rig.mem.bytes() - before >= walk.end - walk.start);
    }

    /// A recorder keeps ranges only while on, and none that is empty.
    #[test]
    fn a_recorder_records_while_on() {
        let r = Recorder::default();
        r.note(&[0..10], u64::MAX);
        r.note_held(&(0..10));
        r.start(Blocks { id: 1, block: 100 });
        r.note(&[5..5, 20..30, 0..10], u64::MAX);
        // in memory: in a block recorded, empty, partly in another block, then in that one
        for held in [40..50, 300..300, 95..105, 150..160] {
            r.note_held(&held);
        }
        assert_eq!(r.stop(), Some(vec![(20, 10), (0, 10), (95, 10)]));
        r.note(&[40..50], u64::MAX);
        assert_eq!(r.stop(), None);
    }
}
