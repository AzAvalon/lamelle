//! Read whole-slide images from local files, URLs or a caller-configured object store.
//!
//! Open a [`Slide`] on the default engine with [`Slide::open`] or share an
//! [`Engine`] across slides. Use [`ReadRequest::builder`] to
//! construct a [`ReadRequest`]; [`Slide::read`] returns an owned [`Image`].
//! Collect finite inputs with [`Slide::read_batch`] or process one result at
//! a time with [`Slide::read_stream`] or [`Slide::read_stream_unordered`].
//! One engine supports both `engine.open(path).await` and, on native targets,
//! `engine.open_blocking(path)` for synchronous I/O.
//!
//! Binding and benchmark hooks are not part of this API, even when another
//! dependency enables internal features.
//!
//! ```compile_fail
//! use lamelle::tuning::Tuning;
//! ```
//! ```compile_fail
//! use lamelle::Backend;
//! ```
//! ```compile_fail
//! use lamelle::Location;
//! ```
//! ```compile_fail
//! use lamelle::MemDir;
//! ```
//! ```compile_fail
//! let _ = lamelle::Engine::builder().tuning(Default::default());
//! ```
//! ```compile_fail
//! let _ = lamelle::Engine::backend_dir;
//! ```

#![doc(html_logo_url = "https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/logo.svg")]
#![deny(unsafe_code)]

mod asynchronous;
mod engine;
mod request;
mod stream;
pub use request::ReadRequest;
pub use stream::{ReadStream, StreamOptions, UnorderedReadStream};
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(feature = "deepzoom")]
pub use asynchronous::DeepZoom;
pub use asynchronous::Slide;
pub use engine::{ByteSize, Engine, EngineBuilder};

/// Native handles that perform I/O on the calling thread.
#[cfg(not(target_arch = "wasm32"))]
pub mod blocking;

#[cfg(feature = "deepzoom")]
mod pyramid;
#[cfg(feature = "deepzoom")]
pub use pyramid::DeepZoomOptions;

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
        CacheStats, Histogram, PoolStats, ReadStats, SlideStats, Stats, StoreStats, TaskStats,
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
pub mod output {
    pub use lamelle_core::{OutLayout, Sink};
}

pub use lamelle_core::{Bytes, Error, Image, OpenOptions, PixelFormat, Region, Result};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

#[cfg(all(doctest, feature = "deepzoom", feature = "s3"))]
#[doc = include_str!("../GUIDE.md")]
struct Guide;
