//! Implementation shared by the `lamelle` facade, bindings and development tools.
//! Applications should use `lamelle`, not this version-locked implementation.
//!
//! The module named `core` shadows the `core` crate inside this crate. Code that needs the
//! language's `core` crate writes `::core`.

#![doc(html_logo_url = "https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/logo.svg")]
#![deny(unsafe_code)]
#![warn(missing_docs)]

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
#[cfg(test)]
pub(crate) mod test_support;

/// What a browser binding plugs in: the clock of its engines' durations (`performance.now()`);
/// native targets have their own, and it does nothing there.
pub use crate::core::telemetry::set_clock;
pub use crate::formats::{UnknownZarrCodec, ZarrCodec, slide_path};
pub use crate::{
    api::{
        AssociatedInfo, Engine, EngineBuilder, Image, ImageInfo, Level, Location, OpenOptions,
        Order, ReadRequest, ReadStream, Slide, Stats, StreamedRead, TileGrid,
    },
    core::{
        cache::CacheStats,
        error::{
            ChunkAt, CodecName, Corrupt, CorruptKind, Error, ErrorKind, Feature, InvalidRequest,
            Limit, Result, StorageClass, StorageError,
        },
        exec::{OutLayout, PoolStats, Sink},
        geom::{Region, Size},
        io::{
            Access, Advice, Blob, BoxFut, Dir, Entry, MaybeSend, MaybeSync, MemBlob, MemDir,
            ReadAt, ReadAtBlob, Version,
        },
        limits::Limits,
        pixel::{Color, PixelFormat, SampleLayout, SampleType},
        size::ByteSize,
        source::{Container, Metadata, Plane, Vendor},
        telemetry::{Histogram, ReadStats, SlideStats},
    },
    local::LocalOptions,
    store::{DiskCache, StoreOptions, StoreStats},
};
/// What a binding plugs in: the requests of a store over its own client (a browser's `fetch`),
/// where the futures nobody awaits run (its event loop), parsed tables shared with other engines
/// (a browser page's workers), locations and messages without the secrets of their URLs, and the
/// form of the paths a caller gives. Not for applications.
pub use crate::{
    core::{
        io::{normalize, redact, redact_urls},
        plan::SharedTables,
        task::Spawn,
    },
    store::{Backend, ObjectMeta, Opened},
};
/// Switches and numbers the benchmarks change between runs: where reads decode, fan-out, band
/// size, buffer recycling. Unstable and exempt from semver: not for applications.
pub mod tuning {
    pub use crate::core::tuning::{DecodeOn, RegionDecode, Tuning};
}
/// The bytes every blob hands out. With the feature `object-store`, the public API also takes
/// the `ObjectStore` clients of the `object_store` crate; it has no other type of a dependency.
pub use bytes::Bytes;
