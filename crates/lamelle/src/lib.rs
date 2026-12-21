//! Read whole-slide images from local files, URLs or a caller-configured object store.
//!
//! Open a [`Slide`] on the default engine with [`Slide::open`] or share an
//! [`Engine`] across slides. Use [`ReadRequest::builder`] to
//! construct a [`ReadRequest`]; [`Slide::read`] returns an owned [`Image`].
//! One engine supports both `engine.open(path).await` and, on native targets,
//! `engine.open_blocking(path)` for synchronous I/O.
//!
//! In the browser, use the `lamelle-wasm` package: this crate builds for `wasm32` but cannot
//! start an engine there ([`Engine::global`] panics, [`EngineBuilder::build`] fails).

#![doc(html_logo_url = "https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/logo.svg")]
#![deny(unsafe_code)]

mod asynchronous;
mod engine;
mod options;
mod request;
pub use options::OpenOptions;
pub use request::ReadRequest;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(feature = "deepzoom")]
pub use asynchronous::DeepZoom;
pub use asynchronous::Slide;
pub use engine::{ByteSize, Engine, EngineBuilder, Source};

/// Native handles that perform I/O on the calling thread.
#[cfg(not(target_arch = "wasm32"))]
pub mod blocking;

#[cfg(feature = "deepzoom")]
mod pyramid;
#[cfg(feature = "deepzoom")]
pub use pyramid::DeepZoomOptions;

/// The builders of [`ReadRequest`], [`OpenOptions`] and [`DeepZoomOptions`], and the type states that track
/// which of their settings are given: name them to keep a partly built request, for example a
/// level and a size reused at many origins.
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

/// Engine limits, local file access and remote storage configuration.
pub mod config {
    pub use lamelle_core::{DiskCache, Limits, LocalOptions, StoreOptions};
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
