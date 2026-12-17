//! Implementation shared by the `lamelle` facade, bindings and development tools.
//! Applications should use `lamelle`, not this version-locked implementation.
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

/// What a browser binding plugs in: the clock of its engines' durations (`performance.now()`);
/// native targets have their own, and it does nothing there.
pub use crate::core::telemetry::set_clock;
pub use crate::{
    api::{
        AssociatedInfo, Engine, EngineBuilder, Image, ImageInfo, Level, Location, OpenOptions,
        ReadRequest, ReadStream, Slide, Stats, StreamOptions, TileGrid, UnorderedReadStream,
    },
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
        task::sync::TaskStats,
        telemetry::{Histogram, ReadStats, SlideStats},
    },
    local::LocalOptions,
    store::{DiskCache, StoreOptions, StoreStats},
};
/// What a binding plugs in: the requests of a store over its own client (a browser's `fetch`),
/// where the futures nobody awaits run (its event loop), and parsed tables shared with other
/// engines (a browser page's workers). Not for applications.
pub use crate::{
    core::{plan::SharedTables, task::Spawn},
    store::{Backend, ObjectMeta, Opened},
};
/// Switches and numbers the benchmarks change between runs: where reads decode, fan-out, band
/// size, buffer recycling. Unstable and exempt from semver: not for applications.
pub mod tuning {
    pub use crate::core::tuning::{DecodeOn, RegionDecode, Tuning};
}
/// The bytes every blob hands out: the one dependency type of the public API.
pub use bytes::Bytes;
