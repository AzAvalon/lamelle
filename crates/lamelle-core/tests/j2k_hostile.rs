//! Hostile JPEG 2000 codestreams are refused without a large allocation: a few hundred bytes
//! that declare planes of a gigabyte, code-blocks past the standard, a tile grid past the cap.
//! The peak of live heap bytes over each input stays far below what the input declares.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

struct Peak;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to `System`, which upholds the contract; the counters only
// observe the sizes.
unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: the caller upholds the contract of `alloc`, which `System` takes as it is.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let live = LIVE.fetch_add(l.size(), Relaxed) + l.size();
            PEAK.fetch_max(live, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        // SAFETY: `p` came from `alloc` or `realloc` with `l`, as `dealloc` requires.
        unsafe { System.dealloc(p, l) };
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        // SAFETY: the caller upholds the contract of `realloc`, which `System` takes as it is.
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            LIVE.fetch_sub(l.size(), Relaxed);
            let live = LIVE.fetch_add(new, Relaxed) + new;
            PEAK.fetch_max(live, Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Peak = Peak;

/// The most heap `f` holds at once, over what was live before it.
fn peak_of(f: impl FnOnce()) -> usize {
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    f();
    PEAK.load(Relaxed).saturating_sub(before)
}

/// SOC and a SIZ marker for `w` x `h`, tiles of `tile`, `comps` 8-bit components, then `rest`.
fn codestream(w: u32, h: u32, tile: u32, comps: u16, rest: &[u8]) -> Vec<u8> {
    let mut cs = vec![0xff, 0x4f, 0xff, 0x51];
    cs.extend_from_slice(&(38 + 3 * comps).to_be_bytes());
    cs.extend_from_slice(&[0, 0]);
    for v in [w, h, 0, 0, tile, tile, 0, 0] {
        cs.extend_from_slice(&v.to_be_bytes());
    }
    cs.extend_from_slice(&comps.to_be_bytes());
    for _ in 0..comps {
        cs.extend_from_slice(&[7, 1, 1]);
    }
    cs.extend_from_slice(rest);
    cs
}

/// A COD marker with the code-block exponents `xcb` and `ycb` (the stored values, minus 2).
fn cod(xcb: u8, ycb: u8) -> Vec<u8> {
    vec![
        0xff, 0x52, 0, 12, 0, 0, 0, 1, 0, 5, xcb, ycb, 0, 0, 0xff, 0xd9,
    ]
}

const BOUND: usize = 96 << 20;

#[test]
fn hostile_codestreams_hold_little_memory() {
    let mut inputs: Vec<(&str, Vec<u8>)> = vec![
        // 11033 x 12161 x 3 components: 1.6 GB of planes (the fuzzer's 347 bytes)
        ("planes over the budget", {
            let mut v = include_bytes!("../fuzz/regressions/j2k/planes-over-budget").to_vec();
            v.remove(0);
            v
        }),
        (
            "code-blocks of 2^11",
            include_bytes!("../fuzz/regressions/j2k/pure-code-blocks-2-11")[1..].to_vec(),
        ),
        (
            "thin image",
            include_bytes!("../fuzz/regressions/j2k/pure-tag-trees-thin-image")[1..].to_vec(),
        ),
        (
            "tile before the image",
            include_bytes!("../fuzz/regressions/j2k/pure-tile-before-image")[1..].to_vec(),
        ),
        // 3 components of 2^15 x 2^15 samples, a header only
        (
            "planes of 12 GB",
            codestream(32768, 32768, 32768, 3, &cod(4, 4)),
        ),
        // a tile grid of 65536 tiles, the decoder's own cap and 16 times the default `j2k_tiles`
        ("65536 tiles", codestream(4096, 4096, 16, 1, &cod(4, 4))),
        // code-blocks of 2^10 x 2^10, past the 2^12 samples of the standard
        (
            "code-blocks over the area",
            codestream(1024, 1024, 1024, 1, &cod(8, 8)),
        ),
        // 16384 components
        (
            "16384 components",
            codestream(64, 64, 64, 16384, &cod(4, 4)),
        ),
    ];
    for (_, v) in &mut inputs {
        // the fuzz target's mode byte first: no YCbCr, no reduction
        v.insert(0, 0);
    }
    for (name, data) in &inputs {
        let peak = peak_of(|| lamelle_core::fuzzing::j2k(data));
        assert!(peak < BOUND, "{name}: {} MiB held at once", peak >> 20);
    }
}

/// The tile cap raised to its ceiling, 65536: the decoder itself sets up that many tiles of a
/// header and refuses or decodes them within the same bound.
#[test]
fn the_ceiling_of_the_tile_cap_holds_little_memory() {
    let cs = codestream(4096, 4096, 16, 1, &cod(4, 4));
    let peak = peak_of(|| {
        let mut out = vec![0u8; 4096];
        let _ = lamelle_j2k::Decoder::new().decode_into(&cs, 0, &mut out, 4096);
    });
    assert!(peak < BOUND, "{} MiB held at once", peak >> 20);
}
