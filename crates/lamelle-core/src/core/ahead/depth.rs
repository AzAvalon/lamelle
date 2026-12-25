//! How many windows to prepare ahead of a scan.

/// How a read found its chunks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Found {
    /// All in the cache.
    Ready,
    /// One at least had to be made, or was still being made for someone else.
    Waited,
    /// It makes pixels of its own from what the cache holds or not (a level cut at the reads'
    /// origin): it cannot tell.
    Own,
}

/// What reads lose for chunks that are not ready, on average over the last ones of a slide.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Loss {
    /// The time a read loses: all it takes while a core is idle, else what it waits.
    pub(crate) lost_ns: u64,
    /// The reads that lost some lately, each counting for less as others follow it.
    pub(crate) waits: u64,
    /// The time from one read to the next, of whatever reader.
    pub(crate) every_ns: u64,
    /// All the time a reader spends on a read, what it does between two included.
    pub(crate) read_ns: u64,
    /// The reads seen.
    pub(crate) reads: u64,
    /// The time what is prepared takes to arrive.
    pub(crate) arrival_ns: u64,
    /// The readers take most of the cores: only the time they wait is lost.
    pub(crate) crowded: bool,
}

impl Loss {
    /// A chunk made on another core than the one that reads it costs more: a thread is woken, and
    /// the pixels move from one core's cache to another's. Below this time, or this share of the
    /// readers' time, that is more than there is to win.
    const LEAST_NS: u64 = 50_000;
    const LEAST_SHARE: u64 = 3;
    /// The same when the readers take most of the cores: what is prepared slows them down, on the other
    /// half of their core or between two of their own tiles.
    const LEAST_NS_CROWDED: u64 = 200_000;
    const LEAST_SHARE_CROWDED: u64 = 2;
    /// The first reads of a scan meet on the same chunks: they do not tell what the next ones lose,
    /// unless it is as much as a request to a store takes.
    const LEAST_READS: u64 = 64;
    const MUCH_NS: u64 = 1_000_000;
    /// The first reads of a scan wait, whatever comes next: it takes three waits close together to
    /// reach this, since each counts for less than one by the next read.
    const LEAST_WAITS: u64 = 2;

    /// Reads made while something prepared arrives, by `readers` at once or not: before them, a new
    /// distance shows no effect.
    fn reads_to_arrive(self) -> usize {
        usize::try_from(self.arrival_ns / self.every_ns.max(1)).unwrap_or(usize::MAX)
    }

    fn is_worth_it(self) -> bool {
        let (least_ns, share) = if self.crowded {
            (Loss::LEAST_NS_CROWDED, Loss::LEAST_SHARE_CROWDED)
        } else {
            (Loss::LEAST_NS, Loss::LEAST_SHARE)
        };
        (self.reads >= Loss::LEAST_READS || self.lost_ns >= Loss::MUCH_NS)
            && self.waits >= Loss::LEAST_WAITS
            && self.lost_ns >= least_ns
            && self.lost_ns.saturating_mul(share) >= self.read_ns
    }
}

/// Windows ahead of a scan when its reads first wait.
const START: usize = 4;
/// Windows ahead of a scan at most.
pub(super) const MOST: usize = 1024;
/// Reads without an eviction before the distance may grow past the last one that met one.
const KEPT: usize = 512;

/// The distance to keep ahead of one scan, in windows. It follows what the reads meet: it grows
/// while they lose enough ([`Loss`]), and shrinks when it buys nothing. A scan whose reads
/// never wait stays at 0.
#[derive(Debug)]
pub(super) struct Depth {
    now: usize,
    /// Not grown past: lowered when windows were evicted before their read, and raised again after
    /// [`KEPT`] reads without one.
    ceiling: usize,
    kept: usize,
    /// Reads since `now` last changed: a change shows its effect after as many reads as there
    /// were windows ahead.
    since: usize,
    /// Reads in a row that found most of the windows ahead ready.
    calm: usize,
}

impl Default for Depth {
    fn default() -> Depth {
        Depth {
            now: 0,
            ceiling: MOST,
            kept: 0,
            since: 0,
            calm: 0,
        }
    }
}

impl Depth {
    pub(super) fn windows(&self) -> usize {
        self.now
    }

    /// One more read of the scan. `loss`: what the reads of the slide lose. `ready`: the windows ahead
    /// that are prepared and not read yet.
    pub(super) fn read(&mut self, found: Found, loss: Loss, ready: u64) {
        let ready = usize::try_from(ready).unwrap_or(usize::MAX);
        self.since = self.since.saturating_add(1);
        self.kept += 1;
        if self.kept >= KEPT {
            self.kept = 0;
            self.ceiling = self.ceiling.saturating_mul(2).min(MOST);
        }
        self.calm = if ready.saturating_mul(4) > self.now * 3 {
            self.calm.saturating_add(1)
        } else {
            0
        };
        match found {
            Found::Waited | Found::Own
                if loss.is_worth_it()
                    && self.since > self.now.min(loss.reads_to_arrive().max(START))
                    && self.now < self.ceiling =>
            {
                self.set((self.now * 2).max(START).min(self.ceiling));
            }
            Found::Ready if self.now > 0 && self.calm > self.now * 2 => {
                self.set(self.now - self.now.div_ceil(4));
            }
            _ => {}
        }
    }

    /// A window was prepared and left the cache before its read: the cache does not hold as many.
    pub(super) fn evicted(&mut self) {
        if self.since > self.now {
            self.set(self.now / 2);
            self.ceiling = self.now.max(1);
            self.kept = 0;
        }
    }

    fn set(&mut self, windows: usize) {
        self.now = windows;
        self.since = 0;
        self.calm = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MUCH: Loss = Loss {
        lost_ns: 1_000_000,
        waits: 64,
        read_ns: 1_100_000,
        reads: 1,
        every_ns: 1_000,
        arrival_ns: 1_000_000_000,
        crowded: false,
    };

    /// Reads until the depth stops changing, all alike.
    fn after(d: &mut Depth, reads: usize, found: Found, ready: u64) -> usize {
        for _ in 0..reads {
            d.read(found, MUCH, ready);
        }
        d.windows()
    }

    #[test]
    fn it_grows_only_while_reads_lose_enough() {
        let mut d = Depth::default();
        assert_eq!(after(&mut d, 1000, Found::Ready, 0), 0);
        // too little to win: in time, and in share of the readers' time
        // or lost by one read
        for (lost_ns, read_ns, reads, waits) in [
            (49_000, 49_000, 100, 64),
            (1_000_000, 4_000_000, 100, 64),
            (900_000, 900_000, 63, 64),
            (1_000_000, 1_000_000, 100, 1),
        ] {
            for _ in 0..1000 {
                d.read(
                    Found::Waited,
                    Loss {
                        lost_ns,
                        read_ns,
                        reads,
                        waits,
                        ..MUCH
                    },
                    0,
                );
            }
            assert_eq!(d.windows(), 0, "{lost_ns} of {read_ns}");
        }
        assert_eq!(after(&mut d, 1, Found::Waited, 0), START);
        // the next change waits for the effect of this one
        assert_eq!(after(&mut d, START, Found::Waited, 0), START);
        assert_eq!(after(&mut d, 1, Found::Waited, 0), 2 * START);
        assert_eq!(after(&mut d, 5000, Found::Waited, 0), MOST);
    }

    /// With most of the cores taken, reads have to wait longer, and for more of their time.
    #[rstest::rstest]
    #[case::enough(200_000, 400_000, [true, true])]
    #[case::too_short(199_000, 199_000, [true, false])]
    #[case::too_small_a_share(1_000_000, 2_010_000, [true, false])]
    #[case::neither(49_000, 200_000, [false, false])]
    fn crowded_readers_have_to_lose_more(
        #[case] lost_ns: u64,
        #[case] read_ns: u64,
        #[case] worth: [bool; 2],
    ) {
        let grows = [false, true].map(|crowded| {
            let loss = Loss {
                lost_ns,
                read_ns,
                reads: 100,
                crowded,
                ..MUCH
            };
            let mut d = Depth::default();
            d.read(Found::Waited, loss, 0);
            d.windows() > 0
        });
        assert_eq!(grows, worth);
    }

    #[test]
    fn it_shrinks_to_nothing_when_everything_ahead_is_always_ready() {
        let mut d = Depth::default();
        after(&mut d, 5000, Found::Waited, 0);
        assert_eq!(after(&mut d, 50_000, Found::Ready, 1024), 0);
    }

    #[test]
    fn an_eviction_lowers_its_ceiling_for_a_while() {
        let mut d = Depth::default();
        after(&mut d, 5000, Found::Waited, 0);
        after(&mut d, MOST, Found::Ready, 0);
        d.evicted();
        d.evicted();
        assert_eq!(d.windows(), MOST / 2, "the second one was under way");
        assert_eq!(after(&mut d, KEPT - 1, Found::Waited, 0), MOST / 2);
        assert_eq!(after(&mut d, 5000, Found::Waited, 0), MOST);
    }
}
