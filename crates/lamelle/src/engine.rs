use std::path::{Path, PathBuf};

use crate::{
    OpenOptions, Result, Slide,
    config::{Limits, LocalOptions, StoreOptions},
    stats::Stats,
};

mod sealed {
    pub trait Sealed {}
}

/// What [`Engine::open`] and [`Slide::open`] accept.
///
/// A [`Path`] or [`PathBuf`] is always a local file, whatever its text: a file named
/// `a://b/slide.svs` opens from disk. Text (`&str`, [`String`]) is a URL when it starts with
/// `scheme://` (`https`, `s3`, `gs`, `az`, ... with the matching feature) and a local path
/// otherwise.
///
/// ```no_run
/// # async fn f(engine: lamelle::Engine) -> lamelle::Result<()> {
/// use std::path::{Path, PathBuf};
/// let local = engine.open(Path::new("slides/slide.svs")).await?;
/// let remote = engine.open("s3://bucket/slide.svs").await?;
/// # Ok(()) }
/// ```
pub trait Source: sealed::Sealed {
    #[doc(hidden)]
    fn into_location(self) -> lamelle_core::Location;
}

macro_rules! sources {
    ($($t:ty),*) => {$(
        impl sealed::Sealed for $t {}
        impl Source for $t {
            fn into_location(self) -> lamelle_core::Location {
                self.into()
            }
        }
    )*};
}

// lamelle_core::Location: a path stays a path; text that starts with `scheme://` is a URL.
sources!(&Path, PathBuf, &PathBuf, &str, String, &String);

/// An exact cache capacity. `ByteSize::mib(1)` is 1,048,576 bytes.
///
/// ```compile_fail
/// let _ = lamelle::Engine::builder().tile_cache(512);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize(u64);

impl ByteSize {
    /// Specify a capacity in bytes, including zero to disable a cache.
    pub const fn bytes(bytes: u64) -> Self {
        Self(bytes)
    }

    /// Specify a capacity in whole mebibytes. Widen before shifting to avoid overflow.
    pub const fn mib(mib: u32) -> Self {
        Self((mib as u64) << 20)
    }

    /// Exact number of bytes.
    pub const fn as_bytes(self) -> u64 {
        self.0
    }
}

/// A cheap handle to shared workers, storage clients, caches and memory limits.
/// On native platforms `default()` shares the process engine; use [`Self::builder`]
/// for independent resources.
#[derive(Clone)]
pub struct Engine(pub(crate) lamelle_core::Engine);

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("limits", &self.0.limits())
            .finish_non_exhaustive()
    }
}

/// Configuration for a new independent engine.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct EngineBuilder(lamelle_core::EngineBuilder);

impl EngineBuilder {
    /// Decode threads. Zero selects the engine default.
    pub fn threads(self, n: usize) -> Self {
        Self(self.0.threads(n))
    }

    /// Capacity in bytes for decoded tiles.
    pub fn tile_cache(self, size: ByteSize) -> Self {
        Self(self.0.tile_cache(size.as_bytes()))
    }

    /// Capacity in bytes for parsed tables and their source bytes.
    pub fn metadata_cache(self, size: ByteSize) -> Self {
        Self(self.0.metadata_cache(size.as_bytes()))
    }

    /// Capacity in bytes for composed Deep Zoom blocks.
    pub fn deepzoom_cache(self, size: ByteSize) -> Self {
        Self(self.0.deepzoom_cache(size.as_bytes()))
    }

    /// Set resource limits for opening and reading slides.
    pub fn limits(self, limits: Limits) -> Self {
        Self(self.0.limits(limits))
    }

    /// Configure local file access.
    pub fn local(self, options: LocalOptions) -> Self {
        Self(self.0.local(options))
    }

    /// Configure object storage clients and byte caching.
    pub fn store(self, options: StoreOptions) -> Self {
        Self(self.0.store(options))
    }

    /// Validate settings and start the engine's workers.
    pub fn build(self) -> Result<Engine> {
        self.0.build().map(Engine)
    }
}

impl Engine {
    /// Start configuring an independent engine.
    pub fn builder() -> EngineBuilder {
        EngineBuilder(lamelle_core::Engine::builder())
    }

    /// A handle to the default engine, shared with native blocking callers.
    ///
    /// # Panics
    ///
    /// On `wasm32`, when no binding installed a default engine: a browser engine needs the
    /// spawner of its binding, which this crate does not expose. Use `lamelle-wasm` there.
    pub fn global() -> Self {
        Self(lamelle_core::Engine::global().clone())
    }

    /// Install the default before first use, returning the handle if already set.
    pub fn set_global(engine: Self) -> std::result::Result<(), Self> {
        lamelle_core::Engine::set_global(engine.0).map_err(Self)
    }

    /// Resource limits configured for this engine.
    pub fn limits(&self) -> Limits {
        self.0.limits()
    }

    /// Open a local path or a remote URL with default preferences.
    pub async fn open(&self, location: impl Source) -> Result<Slide> {
        self.0.open_async(location.into_location()).await.map(Slide)
    }

    /// Open a slide with its own preferences, without changing other handles.
    pub async fn open_with(&self, location: impl Source, options: OpenOptions) -> Result<Slide> {
        self.0
            .open_with_async(location.into_location(), options)
            .await
            .map(Slide)
    }

    /// Snapshot of shared resource usage and work.
    pub fn stats(&self) -> Stats {
        self.0.stats()
    }

    /// Evict eligible cache entries without resetting counters or lifetime peaks.
    pub fn clear(&self) {
        self.0.clear();
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::global()
    }
}
