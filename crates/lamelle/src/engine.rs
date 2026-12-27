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
/// A [`Path`] or [`PathBuf`] is always a local file, or the local directory of a DICOM series,
/// whatever its text: a file named `a://b/slide.svs` opens from disk. Text (`&str`, [`String`]) is
/// a URL when it starts with `scheme://` (`https`, `s3`, `gs`, `az`, ... with the matching feature)
/// and a local path otherwise.
///
/// What follows the bucket of an `s3`, `gs` or `az` URL is the key of the object as it is, never
/// encoded: `s3://bucket/slide [1].svs`. An `http` or `https` URL is percent-encoded, as in a
/// browser, and has no query and no fragment: a presigned URL is refused.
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

/// An exact number of bytes. The engine's cache setters take one rather than a bare integer.
///
/// ```compile_fail
/// let _ = lamelle::Engine::builder().tile_cache(512);
/// ```
pub use lamelle_core::ByteSize;

/// The caches, decode threads, limits and storage clients slides share. Cheap to clone: clones
/// are handles to the same engine.
///
/// [`Engine::global`] and `Engine::default()` give the engine of the process;
/// [`Engine::builder`] makes another one, which shares nothing with it.
#[derive(Clone)]
pub struct Engine(pub(crate) lamelle_core::Engine);

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("limits", &self.0.limits())
            .finish_non_exhaustive()
    }
}

/// The settings of a new engine. Those left out keep their defaults.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct EngineBuilder(lamelle_core::EngineBuilder);

impl EngineBuilder {
    /// Decode threads. 0, the default, is one per core.
    pub fn threads(self, n: usize) -> Self {
        Self(self.0.threads(n))
    }

    /// Most memory the decoded tiles may take. Default 256 MiB (128 MiB on 32-bit targets). A large
    /// read is decoded a part at a time: half of this at once, 16 MiB at least and 128 MiB at most.
    pub fn tile_cache(self, size: ByteSize) -> Self {
        Self(self.0.tile_cache(size.as_bytes()))
    }

    /// Most memory the parsed tile tables and headers of slides may take. They serve later reads
    /// and opens. Default 64 MiB (32 MiB on 32-bit targets).
    pub fn metadata_cache(self, size: ByteSize) -> Self {
        Self(self.0.metadata_cache(size.as_bytes()))
    }

    /// Most memory the composed Deep Zoom levels may take
    /// (`DeepZoomOptions::composed_levels`). Default 64 MiB (32 MiB on 32-bit targets).
    pub fn deepzoom_cache(self, size: ByteSize) -> Self {
        Self(self.0.deepzoom_cache(size.as_bytes()))
    }

    /// What one slide may make the engine allocate or do.
    pub fn limits(self, limits: Limits) -> Self {
        Self(self.0.limits(limits))
    }

    /// How local files are read.
    pub fn local(self, options: LocalOptions) -> Self {
        Self(self.0.local(options))
    }

    /// How object storage is read, and how much of it is kept.
    pub fn store(self, options: StoreOptions) -> Self {
        Self(self.0.store(options))
    }

    /// Reads the chunks of Zarr arrays whose codec is called `name` as `codec`. Some writers store
    /// ordinary images or bytes under a name of their own: without this, a slide with a codec
    /// lamelle does not know is refused, and the error names the codec. Call it once for each
    /// name. A name that lamelle knows, or that the specification of Zarr has, keeps its meaning:
    /// `build` refuses it. Of the codec's configuration, only the settings of JPEG that Zarr's `jpeg`
    /// or imagecodecs define are read, such as `encoded_color_space`: they say what the samples of an
    /// image are. A setting lamelle does not know is ignored.
    ///
    /// ```
    /// use lamelle::{Engine, config::ZarrCodec};
    ///
    /// # fn main() -> lamelle::Result<()> {
    /// let engine = Engine::builder().zarr_codec("example.webp", ZarrCodec::Webp).build()?;
    /// # Ok(()) }
    /// ```
    pub fn zarr_codec(self, name: impl Into<String>, codec: crate::config::ZarrCodec) -> Self {
        Self(self.0.zarr_codec(name, codec))
    }

    /// Starts the engine.
    ///
    /// # Errors
    ///
    /// A setting is out of range, a name given with `zarr_codec` is empty or already has a meaning,
    /// or the threads cannot start. The disk cache starts later, when
    /// the engine opens its first URL: a directory it cannot use leaves the cache off, with a
    /// warning in the logs, and no call fails.
    pub fn build(self) -> Result<Engine> {
        self.0.build().map(Engine)
    }
}

impl Engine {
    /// The settings of a new engine, all at their defaults.
    pub fn builder() -> EngineBuilder {
        EngineBuilder(lamelle_core::Engine::builder())
    }

    /// The engine of the process, which [`Slide::open`] uses. The first call makes it, with the
    /// default settings, unless [`Engine::set_global`] installed one.
    ///
    /// # Panics
    ///
    /// When the default engine cannot start its threads, in a container at its limit of threads
    /// for example. [`Slide::open`] returns that error instead. To handle it here, build the
    /// engine with [`Engine::builder`] and install it with [`Engine::set_global`].
    ///
    /// On `wasm32`, when no binding installed a default engine: a browser engine needs the
    /// spawner of its binding, which this crate does not expose. Use the `lamelle` package of npm there.
    #[must_use]
    pub fn global() -> Self {
        Self(lamelle_core::Engine::global().clone())
    }

    /// [`Engine::global`], with an error when the engine cannot start.
    pub(crate) fn start_global() -> Result<Self> {
        lamelle_core::Engine::start_global().cloned().map(Self)
    }

    /// Makes `engine` the one [`Engine::global`] returns. Call it before the first use of the
    /// default engine.
    ///
    /// # Errors
    ///
    /// The process already has a default engine: `engine` is given back.
    pub fn set_global(engine: Self) -> std::result::Result<(), Self> {
        lamelle_core::Engine::set_global(engine.0).map_err(Self)
    }

    /// The limits the engine was built with.
    #[must_use]
    pub fn limits(&self) -> Limits {
        self.0.limits()
    }

    /// Opens a slide from a local path or a URL ([`Source`]).
    ///
    /// # Errors
    ///
    /// The slide does not exist, its format is not one lamelle reads, it is damaged or past a
    /// limit, or its storage failed: see [`Error::kind`](crate::Error::kind).
    pub async fn open(&self, location: impl Source) -> Result<Slide> {
        self.0.open_async(location.into_location()).await.map(Slide)
    }

    /// [`Engine::open`] with options for this slide only.
    ///
    /// # Errors
    ///
    /// As [`Engine::open`], or the options are invalid.
    pub async fn open_with(&self, location: impl Source, options: OpenOptions) -> Result<Slide> {
        self.0
            .open_with_async(location.into_location(), options.0)
            .await
            .map(Slide)
    }

    /// What the engine holds and has done, for every slide opened on it, closed ones included.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.0.stats()
    }

    /// Empties the caches in memory, but for the entries reads are using. Slides stay open, the
    /// disk cache keeps its files and the counters keep their values.
    pub fn clear(&self) {
        self.0.clear();
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::global()
    }
}
