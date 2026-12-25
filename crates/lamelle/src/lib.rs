//! Reads whole-slide images, the very large image pyramids of digital pathology, from local
//! files and from object storage.
//!
//! ```no_run
//! use lamelle::{ReadRequest, blocking::Slide};
//!
//! # fn main() -> lamelle::Result<()> {
//! let slide = Slide::open("slide.svs")?;
//! let request = ReadRequest::builder().level(0).location(0, 0).size(512, 512).build();
//! let image = slide.read(request)?;
//! assert_eq!((image.width(), image.height()), (512, 512));
//! # Ok(()) }
//! ```
//!
//! [`Slide`] is async and [`blocking::Slide`] blocks the calling thread; both have the same
//! methods. An [`Engine`] holds the caches, the threads and the settings its slides share:
//! `engine.open(path).await` and `engine.open_blocking(path)` open slides on it, and
//! [`Slide::open`] uses the engine of the process.
//!
//! The [guide](https://github.com/AzAvalon/lamelle/blob/main/crates/lamelle/GUIDE.md) shows
//! settings, object storage, Deep Zoom, errors and untrusted files, with examples.
//!
//! # Features
//!
//! - `s3`, `gcs`, `azure`, `http`: open `s3://`, `gs://`, `az://`, `abfs(s)://` and `http(s)://`
//!   URLs.
//! - `object-store`: open slides with an `object_store` client of yours.
//! - `deepzoom`: Deep Zoom tiles and thumbnails.
//! - `avx512`: AVX-512 kernels in the decoders, for the x86-64 processors that have it. The others
//!   keep AVX2, and the pixels are the same.
//! - `tracing` (default): send the library's events to the `tracing` crate.
//!
//! # WebAssembly
//!
//! In the browser, use the `lamelle` package of npm: this crate builds for `wasm32` but cannot
//! start an engine there ([`Engine::global`] panics, [`EngineBuilder::build`] fails).

#![doc(html_logo_url = "https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/logo.svg")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![deny(unsafe_code)]
#![warn(missing_docs)]

mod asynchronous;
mod engine;
mod options;
mod request;
mod stream;
pub use options::OpenOptions;
pub use request::ReadRequest;
pub use stream::{Order, ReadStream, StreamedRead};
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(feature = "deepzoom")]
pub use asynchronous::DeepZoom;
pub use asynchronous::Slide;
pub use engine::{ByteSize, Engine, EngineBuilder, Source};

/// The same handles as at the crate root, whose methods block the calling thread. Not on
/// `wasm32`.
#[cfg(not(target_arch = "wasm32"))]
pub mod blocking;

#[cfg(feature = "deepzoom")]
mod pyramid;
#[cfg(feature = "deepzoom")]
pub use pyramid::DeepZoomOptions;

/// The types of the builders, to name one that is partly filled: a level and a size reused at
/// many origins, for example. Their type states track which settings are given.
///
/// ```
/// use lamelle::{ReadRequest, builders::{ReadRequestBuilder, read_request_builder}};
///
/// type Patch = ReadRequestBuilder<read_request_builder::SetSize<read_request_builder::SetLevel>>;
/// let patch: Patch = ReadRequest::builder().level(1).size(224, 224);
/// let requests: Vec<ReadRequest> =
///     [(0, 0), (224, 0)].map(|(x, y)| patch.clone().location(x, y).build()).into();
/// assert_eq!(requests.len(), 2);
/// ```
pub mod builders {
    pub use crate::options::{OpenOptionsBuilder, open_options_builder};
    #[cfg(feature = "deepzoom")]
    pub use crate::pyramid::{DeepZoomOptionsBuilder, deep_zoom_options_builder};
    pub use crate::request::{ReadRequestBuilder, read_request_builder};
}

#[cfg(all(feature = "object-store", not(target_arch = "wasm32")))]
pub mod object_store;

/// Geometry and rendering choices for Deep Zoom pyramids.
#[cfg(feature = "deepzoom")]
pub mod deepzoom {
    pub use lamelle_core::deepzoom::{
        LevelSelection, MAX_THUMBNAIL_PIXELS, ResizeFilter, TileRegion,
    };
}

/// Slide descriptions, image planes and native tile grids.
pub mod metadata {
    pub use lamelle_core::{
        AssociatedInfo, Color, Container, ImageInfo, Level, Metadata, Plane, SampleLayout,
        SampleType, TileGrid, Vendor,
    };
}

/// Engine limits, local file access, remote storage and format configuration.
pub mod config {
    pub use lamelle_core::{
        DiskCache, Limits, LocalOptions, StoreOptions, UnknownZarrCodec, ZarrCodec,
    };
}

/// Engine resource snapshots.
pub mod stats {
    pub use lamelle_core::{
        CacheStats, Histogram, PoolStats, ReadStats, SlideStats, Stats, StoreStats,
    };
}

/// Details for classifying and inspecting errors.
pub mod error {
    pub use lamelle_core::{
        ChunkAt, CodecName, Corrupt, CorruptKind, ErrorKind, Feature, InvalidRequest, Limit,
        StorageClass, StorageError,
    };
}

/// Direct pixel writes into application-owned storage.
///
/// ```
/// use lamelle::{PixelFormat, output::{OutLayout, Size}};
///
/// let layout = OutLayout::new(PixelFormat::Rgb8, 4, 2, 12);
/// let Size { w, h } = layout.size;
/// assert_eq!((w, h), (4, 2));
/// ```
pub mod output {
    pub use lamelle_core::{OutLayout, Sink, Size};
}

pub use lamelle_core::{Bytes, Error, Image, PixelFormat, Region, Result};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

/// Binding and benchmark hooks are not part of this API, even when another
/// dependency enables internal features.
///
/// ```compile_fail
/// use lamelle::tuning::Tuning;
/// ```
/// ```compile_fail
/// use lamelle::Backend;
/// ```
/// ```compile_fail
/// use lamelle::Location;
/// ```
/// ```compile_fail
/// use lamelle::MemDir;
/// ```
/// ```compile_fail
/// let _ = lamelle::Engine::builder().tuning(Default::default());
/// ```
/// ```compile_fail
/// let _ = lamelle::Engine::backend_dir;
/// ```
#[cfg(doctest)]
struct HiddenApi;

#[cfg(all(doctest, feature = "deepzoom", feature = "s3"))]
#[doc = include_str!("../GUIDE.md")]
struct Guide;
