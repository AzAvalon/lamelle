//! Process-wide settings of the libraries, the same for each: tile cache and pool threads.

use std::sync::{
    Mutex, Once, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

/// Tile cache of every library: 1 GiB (OpenSlide: per slide, the benchmarks open one slide at a
/// time; lamelle: shared by all slides).
pub const CACHE_BYTES: usize = 1 << 30;

static CACHE: AtomicUsize = AtomicUsize::new(CACHE_BYTES);

/// The tile cache budget of the process ([`CACHE_BYTES`] unless [`setup_full`] changed it).
pub fn cache_bytes() -> usize {
    CACHE.load(Ordering::Relaxed)
}

/// Process-wide settings of the libraries, once, before any slide is opened: [`CACHE_BYTES`] of
/// tile cache, and internal pools of `pool_threads` threads (lamelle's decode pool; OpenSlide
/// has none), so that no library decodes on more cores than the others. Pools are sized when
/// they start, so a process benchmarks one thread count.
pub fn setup(pool_threads: usize) {
    setup_full(pool_threads, CACHE_BYTES, |b| b);
}

/// [`setup`], with a tile cache of `cache_bytes` for every library and further changes to
/// lamelle's engine settings (its store, local files and tuning: `run --os`, `--disk-cache`,
/// `--tuning`).
pub fn setup_full(
    pool_threads: usize,
    cache_bytes: usize,
    change: impl FnOnce(lamelle::EngineBuilder) -> lamelle::EngineBuilder,
) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        CACHE.store(cache_bytes, Ordering::Relaxed);
        // the C decoders, as OpenSlide's (feature `c-codecs`), else the pure-Rust ones
        let codecs = if cfg!(feature = "c-codecs") {
            lamelle::CodecOptions::default()
                .jpeg(lamelle::JpegChoice::Turbo)
                .j2k(lamelle::J2kChoice::OpenJpeg)
        } else {
            lamelle::CodecOptions::default()
        };
        let _ = ENGINE_BUILDER.set(change(
            lamelle::Engine::builder()
                .tile_cache(cache_bytes as u64)
                .threads(pool_threads)
                .codecs(codecs),
        ));
    });
}

/// The settings of lamelle's engines ([`setup_full`]).
static ENGINE_BUILDER: OnceLock<lamelle::EngineBuilder> = OnceLock::new();

/// lamelle's engine: the benchmarks open its slides there, and [`clear_lamelle_engine`]
/// empties its caches.
static ENGINE: Mutex<Option<lamelle::Engine>> = Mutex::new(None);

fn build_engine() -> lamelle::Engine {
    ENGINE_BUILDER
        .get()
        .cloned()
        .unwrap_or_else(|| lamelle::Engine::builder().tile_cache(cache_bytes() as u64))
        .build()
        .expect("lamelle engine")
}

/// lamelle's engine, made on first use with the settings of [`setup_full`]. Make
/// it before a timed open: building it starts its threads.
pub fn lamelle_engine() -> lamelle::Engine {
    ENGINE
        .lock()
        .unwrap()
        .get_or_insert_with(build_engine)
        .clone()
}

/// lamelle's engine if one was made, without making one (counters of a run of
/// another library).
pub fn current_lamelle_engine() -> Option<lamelle::Engine> {
    ENGINE.lock().unwrap().clone()
}

/// Empties lamelle's caches, when an engine was made: decoded tiles, tile tables
/// and the store's object bytes ([`lamelle::Engine::clear`]). Its threads and its store's
/// clients stay: every pass starts equally cold.
pub fn clear_lamelle_engine() {
    let engine = ENGINE.lock().unwrap().clone();
    if let Some(engine) = engine {
        engine.clear();
    }
}

/// An engine apart from the run's, for work outside the timed passes (tissue profiles, pixel
/// checks): the bench's decoders, tile cache and pool, and a store of default settings, with
/// no disk cache and no traces on disk. Its opens leave nothing in the run's engine: no open
/// trace, no byte on the run's disk cache, no request-latency estimate.
pub fn side_engine() -> lamelle::Engine {
    ENGINE_BUILDER
        .get()
        .cloned()
        .unwrap_or_else(|| lamelle::Engine::builder().tile_cache(cache_bytes() as u64))
        .store(lamelle::StoreOptions::default())
        .build()
        .expect("lamelle side engine")
}
