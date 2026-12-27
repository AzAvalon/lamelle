//! Traces of reads replayed on a model of a machine: readers, cores, a cache and a store with a
//! latency. It checks what the predictor is for: scans end sooner, hardly anything is fetched for
//! nothing, and other reads are left alone.

use std::collections::{BTreeSet, BinaryHeap, HashMap, VecDeque};

use super::{
    depth::{Found, Loss},
    ledger::Room,
    predictor::{Predictor, Read},
};
use crate::core::{
    geom::{Extent, Rect},
    io::ToFetch,
    test_rng::Rng,
};

const SIDE: i64 = 256;
const LEVEL: Extent = Extent {
    w: 100_000,
    h: 100_000,
};

type Window = (i64, i64);

/// Times in microseconds, sizes in windows.
#[derive(Clone, Copy)]
struct Machine {
    readers: usize,
    cores: usize,
    fetch: u64,
    decode: u64,
    /// What a reader does with a window that is ready.
    paint: u64,
    cache: usize,
}

const STORE: Machine = Machine {
    readers: 4,
    cores: 4,
    fetch: 25_000,
    decode: 1_000,
    paint: 100,
    cache: 1_000,
};

/// A local file: the bytes are there.
const LOCAL: Machine = Machine { fetch: 0, ..STORE };

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Coming,
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    Next { reader: usize },
    Fetched { window: Window, ahead: bool },
    Decoded { window: Window },
}

struct Outcome {
    time: u64,
    /// Windows fetched and decoded, again after an eviction too.
    made: usize,
    reads: usize,
}

struct Sim {
    m: Machine,
    now: u64,
    order: u64,
    events: BinaryHeap<std::cmp::Reverse<(u64, u64, Event)>>,
    windows: HashMap<Window, State>,
    kept: VecDeque<Window>,
    /// Decodes waiting for a core: the reads' own, then those made ahead.
    queues: [VecDeque<Window>; 2],
    busy: usize,
    waiting: HashMap<Window, Vec<usize>>,
    predictor: Option<Predictor>,
    /// Nanoseconds a read loses on average: all the time its window takes, when a core is idle.
    lost: u64,
    /// The windows of each run not made yet.
    runs: HashMap<u64, BTreeSet<Window>>,
    /// The runs that may not be made yet.
    held: BTreeSet<u64>,
    made: usize,
    reads: u64,
}

impl Sim {
    fn at(&mut self, after: u64, event: Event) {
        self.order += 1;
        self.events
            .push(std::cmp::Reverse((self.now + after, self.order, event)));
    }

    fn make(&mut self, window: Window, ahead: bool) {
        self.windows.insert(window, State::Coming);
        self.made += 1;
        self.at(self.m.fetch, Event::Fetched { window, ahead });
    }

    fn start(&mut self) {
        while self.busy < self.m.cores {
            let Some(window) = self.queues.iter_mut().find_map(VecDeque::pop_front) else {
                return;
            };
            self.busy += 1;
            self.at(self.m.decode, Event::Decoded { window });
        }
    }

    /// Reader `reader` asks for `window`.
    fn read(&mut self, reader: usize, window: Window) {
        let state = self.windows.get(&window).copied();
        let ready = state == Some(State::Ready);
        if state.is_none() {
            self.make(window, false);
        }
        if ready {
            self.at(self.m.paint, Event::Next { reader });
        } else {
            self.waiting.entry(window).or_default().push(reader);
        }
        let lost = if ready || self.busy >= self.m.cores {
            0
        } else {
            (self.m.fetch + self.m.decode) * 1_000
        };
        self.reads += 1;
        self.lost = self.lost - self.lost / 16 + lost / 16;
        let read = Read {
            image: 0,
            level: 0,
            reduce: 0,
            rect: Rect::new(window.0, window.1, 256, 256),
            extent: LEVEL,
            found: if ready { Found::Ready } else { Found::Waited },
            loss: Loss {
                lost_ns: self.lost,
                waits: 64,
                read_ns: self.lost,
                reads: self.reads,
                every_ns: 1_000_000,
                arrival_ns: self.m.fetch * 1_000,
                crowded: false,
            },
            windows: self.m.cache as u64 / 4,
            stored: 256 << 10,
            room: (self.m.cache as u64 / 4) * (256 << 10),
        };
        let Some(p) = &mut self.predictor else {
            return;
        };
        let room = Room {
            own: read.room,
            shared: read.room,
        };
        for run in p.read(&read) {
            let mut missing = BTreeSet::new();
            for y in (run.rect.y..run.rect.y_end()).step_by(256) {
                for x in (run.rect.x..run.rect.x_end()).step_by(256) {
                    if self.windows.get(&(x, y)) != Some(&State::Ready) {
                        missing.insert((x, y));
                    }
                }
            }
            // a local file has nothing to fetch: its runs wait until they may be decoded
            let need = ToFetch {
                bytes: missing.len() as u64 * read.stored,
                on_disk: 0,
            };
            p.ledger.decodes(run.id, missing.len() as u64);
            if self.m.fetch == 0 || !p.ledger.may_fetch(run.id, need, room) {
                self.held.insert(run.id);
            }
            self.runs.insert(run.id, missing);
        }
        p.ledger.admit(room);
        p.ledger.bring_near(read.windows);
        let changes = p.take_changes();
        for id in if self.m.fetch == 0 {
            changes.near
        } else {
            changes.admitted
        } {
            self.held.remove(&id);
        }
        for id in changes.done {
            if self.held.remove(&id) {
                self.runs.remove(&id);
            }
        }
        let free: BTreeSet<Window> = self
            .runs
            .iter()
            .filter(|(id, _)| !self.held.contains(id))
            .flat_map(|(_, missing)| missing)
            .copied()
            .collect();
        for window in free {
            if !self.windows.contains_key(&window) {
                self.make(window, true);
            }
        }
        self.settle();
    }

    fn settle(&mut self) {
        if let Some(p) = &mut self.predictor {
            self.runs.retain(|id, missing| {
                if missing.is_empty() {
                    p.ledger.prepared(*id);
                }
                !missing.is_empty()
            });
        }
    }

    fn decoded(&mut self, window: Window) {
        self.busy -= 1;
        self.windows.insert(window, State::Ready);
        self.kept.push_back(window);
        if self.kept.len() > self.m.cache
            && let Some(old) = self.kept.pop_front()
        {
            self.windows.remove(&old);
        }
        for missing in self.runs.values_mut() {
            missing.remove(&window);
        }
        self.settle();
        for reader in self.waiting.remove(&window).unwrap_or_default() {
            self.at(self.m.paint, Event::Next { reader });
        }
    }
}

/// Reads `trace` in its order, each reader taking the next window when it is done with one.
fn replay(m: Machine, trace: &[Window], ahead: bool) -> Outcome {
    let mut sim = Sim {
        m,
        now: 0,
        order: 0,
        events: BinaryHeap::new(),
        windows: HashMap::new(),
        kept: VecDeque::new(),
        queues: [VecDeque::new(), VecDeque::new()],
        busy: 0,
        waiting: HashMap::new(),
        predictor: ahead.then(Predictor::default),
        lost: 0,
        runs: HashMap::new(),
        held: BTreeSet::new(),
        made: 0,
        reads: 0,
    };
    for reader in 0..m.readers {
        sim.at(0, Event::Next { reader });
    }
    let (mut reads, mut done) = (trace.iter(), 0);
    let mut time = 0;
    while let Some(std::cmp::Reverse((at, _, event))) = sim.events.pop() {
        sim.now = at;
        match event {
            Event::Next { reader } => {
                time = at;
                if let Some(&window) = reads.next() {
                    done += 1;
                    sim.read(reader, window);
                }
            }
            Event::Fetched { window, ahead } => {
                // a read that waits for a window moves it before those nobody waits for
                let first = !ahead || sim.waiting.contains_key(&window);
                sim.queues[usize::from(!first)].push_back(window);
            }
            Event::Decoded { window } => sim.decoded(window),
        }
        sim.start();
    }
    assert_eq!(done, trace.len(), "a reader never got its window");
    Outcome {
        time,
        made: sim.made,
        reads: done,
    }
}

/// `cols` x `rows` windows from (20, 30) windows on, those of `tissue`, by rows or by columns.
fn scan(cols: i64, rows: i64, columns: bool, tissue: impl Fn(i64, i64) -> bool) -> Vec<Window> {
    let (lines, along) = if columns { (cols, rows) } else { (rows, cols) };
    (0..lines)
        .flat_map(|l| (0..along).map(move |a| if columns { (l, a) } else { (a, l) }))
        .filter(|&(c, r)| tissue(c, r))
        .map(|(c, r)| ((20 + c) * SIDE, (30 + r) * SIDE))
        .collect()
}

fn shuffled(mut windows: Vec<Window>) -> Vec<Window> {
    let mut rng = Rng::new(9);
    for i in (1..windows.len()).rev() {
        let j = usize::try_from(rng.below(i as u64 + 1)).unwrap();
        windows.swap(i, j);
    }
    windows
}

/// Screens of `cols` x `rows` windows, moved by one window ten times from each of 30 places; a
/// window is read once.
fn viewer(cols: i64, rows: i64) -> Vec<Window> {
    let mut rng = Rng::new(4);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for _ in 0..30 {
        let (mut x, mut y) = (rng.range_i64(0, 300), rng.range_i64(0, 300));
        let (dx, dy) = rng.pick(&[(1, 0), (0, 1), (-1, 0), (0, -1), (1, 1)]);
        for _ in 0..10 {
            for r in 0..rows {
                for c in 0..cols {
                    if seen.insert((x + c, y + r)) {
                        out.push(((x + c) * SIDE, (y + r) * SIDE));
                    }
                }
            }
            (x, y) = (x + dx, y + dy);
        }
    }
    out
}

/// Scans end sooner, by rows and by columns, whatever the number of readers, and make at most 15 %
/// more. The time won is what matters: from a store the readers wait for the latency, from
/// a local file one reader waits for its own decodes.
#[test]
fn scans_end_sooner_and_waste_little() {
    let blob = |c: i64, r: i64| (c - 24).pow(2) + (r - 24).pow(2) < 500 || (c > 36 && r > 30);
    for columns in [false, true] {
        for (name, trace) in [
            ("full", scan(48, 48, columns, |_, _| true)),
            ("holes", scan(48, 48, columns, blob)),
        ] {
            for (m, readers, sooner) in
                [(STORE, 1, 4), (STORE, 4, 3), (STORE, 16, 2), (LOCAL, 1, 2)]
            {
                let m = Machine { readers, ..m };
                let (off, on) = (replay(m, &trace, false), replay(m, &trace, true));
                let case = format!("{name}, columns {columns}, {readers} readers, {}", m.fetch);
                assert!(
                    on.time * sooner <= off.time,
                    "{case}: {} us, {} without",
                    on.time,
                    off.time
                );
                assert!(
                    on.made * 100 <= off.made * 115,
                    "{case}: {} windows made, {} read",
                    on.made,
                    on.reads
                );
            }
        }
    }
}

/// Reads that are no scan make the windows they read, in the time they take, and nothing more.
#[test]
fn other_reads_are_left_alone() {
    let whole = scan(48, 48, false, |_, _| true);
    let blob = scan(48, 48, false, |c, r| {
        (c - 24).pow(2) + (r - 24).pow(2) < 300
    });
    for (name, trace) in [
        ("shuffled patches", shuffled(whole)),
        ("shuffled tissue", shuffled(blob)),
        ("viewer, 512 px", viewer(5, 4)),
        ("viewer, 256 px", viewer(9, 6)),
    ] {
        for m in [STORE, LOCAL] {
            for readers in [1, 4, 16] {
                let m = Machine { readers, ..m };
                let (off, on) = (replay(m, &trace, false), replay(m, &trace, true));
                assert!(
                    on.made <= off.made + off.made / 50,
                    "{name}, {readers} readers: {} windows made, {} without",
                    on.made,
                    off.made
                );
                assert!(
                    on.time <= off.time + off.time / 50,
                    "{name}, {readers} readers"
                );
            }
        }
    }
}

/// With every core busy, or with everything cached, nothing is prepared.
#[test]
fn nothing_is_prepared_without_an_idle_core_or_without_a_wait() {
    let trace = scan(48, 48, false, |_, _| true);
    let busy = Machine {
        readers: 8,
        cores: 4,
        ..LOCAL
    };
    let (off, on) = (replay(busy, &trace, false), replay(busy, &trace, true));
    assert!(on.time <= off.time + off.time / 50);
    assert!(on.made <= off.made + 16);

    let twice: Vec<Window> = trace.iter().chain(&trace).copied().collect();
    let room = Machine {
        cache: 5_000,
        ..STORE
    };
    let (once, both) = (replay(room, &trace, true), replay(room, &twice, true));
    assert!(both.made <= once.made + 60, "the second pass is cached");
}

/// A cache too small for the depth the latency asks for: windows are not made twice over.
#[test]
fn a_small_cache_limits_the_depth() {
    let trace = scan(48, 48, false, |_, _| true);
    for cache in [8, 40, 100] {
        let m = Machine { cache, ..STORE };
        let (off, on) = (replay(m, &trace, false), replay(m, &trace, true));
        assert!(
            on.made * 100 <= off.made * 112,
            "{cache}: {} windows made, {} without",
            on.made,
            off.made
        );
        assert!(on.time <= off.time, "{cache}");
    }
}
