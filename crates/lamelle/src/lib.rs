//! lamelle reads whole-slide images, the large image pyramids of digital pathology, from local
//! files and from object storage.
//!
//! Open a slide with [`Slide::open`] (on the global engine) or [`Engine::open`], read windows
//! with [`Slide::read`]. `README.md` and `GUIDE.md` beside this crate show the rest.
//!
//! The module named `core` shadows the `core` crate inside this crate. Code that needs the
//! language's `core` crate writes `::core`.

#![doc(html_logo_url = "https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/logo.svg")]
#![deny(unsafe_code)]

mod api;
mod codecs;
#[cfg(not(feature = "testing"))]
mod core;
#[cfg(feature = "testing")]
#[doc(hidden)]
pub mod core;
#[cfg(feature = "deepzoom")]
pub mod deepzoom;
mod formats;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing;
mod local;
mod store;

pub use crate::store::{DiskCache, StoreOptions, StoreStats};
pub use crate::{
    api::{
        AssociatedInfo, Engine, EngineBuilder, Image, ImageInfo, Level, Location, OpenOptions,
        ReadRequest, Slide, Stats, TileGrid,
    },
    codecs::{CodecOptions, J2kChoice, JpegChoice},
    core::{
        cache::CacheStats,
        error::{
            ChunkAt, CodecName, Corrupt, CorruptKind, Error, ErrorKind, Feature, InvalidRequest,
            Limit, Result, StorageClass, StorageError,
        },
        exec::{OutLayout, PoolStats, Sink},
        geom::Region,
        io::{
            Access, Advice, Blob, BoxFut, Dir, Entry, MaybeSend, MaybeSync, MemBlob, MemDir,
            ReadAt, ReadAtBlob, Version, slide_path,
        },
        limits::Limits,
        pixel::{Color, PixelFormat, SampleLayout, SampleType},
        source::{Container, Metadata, Plane, Vendor},
    },
    local::LocalOptions,
};
/// What a binding plugs in: the requests of a store over its own client (a browser's `fetch`),
/// where the futures nobody awaits run (its event loop), and parsed tables shared with other
/// engines (a browser page's workers). Not for applications.
#[doc(hidden)]
pub use crate::{
    core::{plan::SharedTables, task::Spawn},
    store::{Backend, ObjectMeta, Opened},
};
/// Switches and numbers the benchmarks change between runs: where reads decode, fan-out, band
/// size, buffer recycling. Unstable and exempt from semver: not for applications.
#[doc(hidden)]
pub mod tuning {
    pub use crate::core::tuning::{DecodeOn, Tuning};
}
/// The bytes every blob hands out: the one dependency type of the public API.
pub use bytes::Bytes;

/// The examples of the README, compiled by the doc tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

/// The examples of the guide, compiled by the doc tests. They use Deep Zoom and S3: built with
/// those features only.
#[cfg(all(doctest, feature = "deepzoom", feature = "s3"))]
#[doc = include_str!("../GUIDE.md")]
struct Guide;
