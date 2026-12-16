//! Read whole-slide images from local files, object storage or your own source.
//!
//! Open a [`Slide`] on the default engine with [`Slide::open`] or share an
//! [`Engine`] across slides. Use [`Region::level`] or [`Region::level0`] to
//! construct a [`ReadRequest`]; [`Slide::read`] returns an owned [`Image`].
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
//! let _ = lamelle::Engine::builder().tuning(Default::default());
//! ```
//! ```compile_fail
//! let _ = lamelle::Engine::backend_dir;
//! ```

#![doc(html_logo_url = "https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/logo.svg")]
#![deny(unsafe_code)]

mod asynchronous;
mod engine;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(feature = "deepzoom")]
pub use asynchronous::DeepZoom;
pub use asynchronous::Slide;
pub use engine::{Engine, EngineBuilder};

/// Native handles that perform I/O on the calling thread.
#[cfg(not(target_arch = "wasm32"))]
pub mod blocking;

/// Shared Deep Zoom geometry and settings.
#[cfg(feature = "deepzoom")]
pub mod deepzoom {
    pub use crate::DeepZoom;
    pub use lamelle_core::deepzoom::{
        DeepZoomOptions, LevelSelection, MAX_THUMBNAIL_PIXELS, ResizeFilter, TileRegion,
    };
}
pub use lamelle_core::{
    Access, Advice, AssociatedInfo, Blob, BoxFut, Bytes, CacheStats, ChunkAt, CodecName, Color,
    Container, Corrupt, CorruptKind, Dir, DiskCache, Entry, Error, ErrorKind, Feature, Image,
    ImageInfo, InvalidRequest, Level, Limit, Limits, LocalOptions, Location, MaybeSend, MaybeSync,
    MemBlob, MemDir, Metadata, OpenOptions, OutLayout, PixelFormat, Plane, PoolStats, ReadAt,
    ReadAtBlob, ReadRequest, Region, Result, SampleLayout, SampleType, Sink, Stats, StorageClass,
    StorageError, StoreOptions, StoreStats, TileGrid, Vendor, Version, slide_path,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

#[cfg(all(doctest, feature = "deepzoom", feature = "s3"))]
#[doc = include_str!("../GUIDE.md")]
struct Guide;
