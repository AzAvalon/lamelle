//! The library's error type.
//!
//! Building an error is a cold path: formatting values into a detail there is fine. `Display`
//! builds the message from the fields, so nothing is formatted where an error is not returned.
//! No message holds file content, credentials or a URL query: locations go through
//! `redact` (`core::io`).

use std::{any::Any, borrow::Cow, error::Error as StdError, fmt, sync::Arc};

use super::{io::redact, pixel::PixelFormat, source::Container};

/// An error from anywhere, for the source of another one.
pub type BoxError = Box<dyn StdError + Send + Sync>;

/// Every error the library returns. [`Error::kind`] tells what a caller can do about it.
/// `source()` gives the underlying error where there is one.
///
/// For the details, match on the variant of [`Error::root`], not on the error itself: a read
/// that waited for a chunk another read was loading gets that read's error in
/// [`Error::Shared`], so the same failure has one variant or the other depending on what else
/// is running.
#[non_exhaustive]
#[derive(Debug)]
pub enum Error {
    /// The slide, or one of the files it is made of, does not exist.
    #[non_exhaustive]
    NotFound {
        /// The path or URL looked for, without credentials or query.
        path: String,
    },
    /// Reading from the file system failed.
    Io(std::io::Error),
    /// An object-store request failed.
    Storage(StorageError),
    /// No driver recognises the file.
    #[non_exhaustive]
    UnknownFormat {
        /// The path or URL of the file, without credentials or query.
        location: String,
    },
    /// The format is recognised, but the file uses something this library does not read.
    #[non_exhaustive]
    Unsupported {
        /// The file family recognised.
        container: Container,
        /// What the file uses.
        feature: Feature,
    },
    /// The file is damaged or inconsistent.
    Corrupt(Corrupt),
    /// Compressed image data could not be decoded.
    #[non_exhaustive]
    Decode {
        /// The codec that refused the data.
        codec: CodecName,
        /// The stored chunk the data belongs to, when known.
        at: Option<ChunkAt>,
        /// The codec's own error.
        source: BoxError,
    },
    /// The request does not fit the slide or the call.
    InvalidRequest(InvalidRequest),
    /// A size, offset or count is over one of the [`Limits`](super::limits::Limits), a
    /// thumbnail has too many pixels, or a size does
    /// not fit the address space of this platform.
    #[non_exhaustive]
    LimitExceeded {
        /// The limit.
        limit: Limit,
        /// The value the slide or the request needs.
        value: u64,
        /// The most allowed.
        max: u64,
    },
    /// The call needs a Cargo feature this build does not have.
    FeatureDisabled(&'static str),
    /// The slide has no associated image of that name.
    NoAssociatedImage(String),
    /// The read was cancelled.
    Cancelled,
    /// A fetch nobody waits for ([`Blob::get_spare`](crate::core::io::Blob::get_spare)) was given up:
    /// the store has no request slot to spare for it. Not a failure, and never the error of a read.
    #[doc(hidden)]
    NotAdmitted,
    /// An error several reads got, because they needed the same chunk or table. `kind()`,
    /// `source()` and `Display` forward to it, and [`Error::root`] gives it.
    Shared(Arc<Error>),
}

/// What a caller can do about an error.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The slide or one of its files does not exist.
    NotFound,
    /// The file is a slide this build does not read.
    Unsupported,
    /// The file is damaged, inconsistent or hostile: reading it again gives the same error.
    BadInput,
    /// The storage failed: the same call may succeed later.
    Retryable,
    /// A file of the slide was replaced since the slide was opened ([`StorageClass::Changed`]).
    /// Every read of this slide that needs the file fails: open the slide again.
    Changed,
    /// The call needs a change: another request, buffer or setting, or other credentials. A
    /// cancelled read ([`Error::Cancelled`]) is of this kind too, as the caller ended it.
    Caller,
    /// A bug of the library, reached by this input.
    Internal,
}

impl Error {
    /// What a caller can do about the error.
    pub fn kind(&self) -> ErrorKind {
        match self {
            Error::NotFound { .. } => ErrorKind::NotFound,
            Error::Io(e) => io_kind(e),
            Error::Storage(s) => s.class.kind(),
            Error::UnknownFormat { .. } | Error::Unsupported { .. } | Error::FeatureDisabled(_) => {
                ErrorKind::Unsupported
            }
            Error::Corrupt(c) if c.what == CorruptKind::Panicked => ErrorKind::Internal,
            Error::Corrupt(_) | Error::Decode { .. } => ErrorKind::BadInput,
            Error::LimitExceeded { limit, .. } => match limit {
                // what the caller asked for: a smaller read passes
                Limit::ReadBytes | Limit::PlannedTiles | Limit::ThumbnailPixels => {
                    ErrorKind::Caller
                }
                _ => ErrorKind::BadInput,
            },
            Error::InvalidRequest(_)
            | Error::NoAssociatedImage(_)
            | Error::Cancelled
            | Error::NotAdmitted => ErrorKind::Caller,
            Error::Shared(e) => e.kind(),
        }
    }

    /// The error itself, out of any [`Error::Shared`] around it: the one to match on.
    ///
    /// ```
    /// # use lamelle_core::{Error, StorageClass};
    /// fn is_denied(e: &Error) -> bool {
    ///     matches!(e.root(), Error::Storage(s) if s.class == StorageClass::Denied)
    /// }
    /// ```
    #[must_use]
    pub fn root(&self) -> &Error {
        let mut e = self;
        while let Error::Shared(inner) = e {
            e = inner;
        }
        e
    }

    /// The storage failed to give the bytes: nothing is known about the file itself. A replaced
    /// file counts, as its bytes are no longer those of the open slide.
    pub(crate) fn storage_failed(&self) -> bool {
        matches!(self.kind(), ErrorKind::Retryable | ErrorKind::Changed)
    }

    /// The storage gave no answer in time, after all the tries of the request.
    pub(crate) fn timed_out(&self) -> bool {
        matches!(self.root(), Error::Storage(s) if s.class == StorageClass::Timeout)
    }

    /// The storage does not take this request, whoever asks again: the credentials may not send it,
    /// or it is not one the server knows.
    pub(crate) fn refused(&self) -> bool {
        matches!(self.root(), Error::Storage(s) if matches!(
            s.class,
            StorageClass::Denied | StorageClass::Client
        ))
    }

    /// The storage gave less than was asked: of a listing, a directory of more objects than one
    /// listing reads.
    pub(crate) fn fell_short(&self) -> bool {
        matches!(self.root(), Error::Storage(s) if s.class == StorageClass::ShortRead)
    }

    /// [`Error::NotFound`] for `path`, redacted.
    pub fn not_found(path: &str) -> Error {
        Error::NotFound {
            path: redact(path).into_owned(),
        }
    }

    /// [`Error::UnknownFormat`] for `location`, redacted.
    pub fn unknown_format(location: &str) -> Error {
        Error::UnknownFormat {
            location: redact(location).into_owned(),
        }
    }
}

/// Local I/O: a missing file, a refused one, an interrupted or timed-out read (worth trying
/// again), a file that ends early (damaged), a path that names no regular file, anything else
/// the system reports (worth trying again).
fn io_kind(e: &std::io::Error) -> ErrorKind {
    use std::io::ErrorKind as Io;
    match e.kind() {
        Io::NotFound => ErrorKind::NotFound,
        Io::PermissionDenied => ErrorKind::Caller,
        Io::UnexpectedEof
        | Io::InvalidData
        | Io::InvalidInput
        | Io::IsADirectory
        | Io::NotADirectory => ErrorKind::BadInput,
        _ => ErrorKind::Retryable,
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotFound { path } => write!(f, "not found: {path}"),
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Storage(s) => s.fmt(f),
            Error::UnknownFormat { location } => write!(f, "unknown slide format: {location}"),
            Error::Unsupported { container, feature } => {
                write!(f, "{container}: unsupported {feature}")
            }
            Error::Corrupt(c) => c.fmt(f),
            Error::Decode { codec, at, source } => {
                write!(f, "{codec} decode error: {source}")?;
                match at {
                    Some(at) => write!(f, " ({at})"),
                    None => Ok(()),
                }
            }
            Error::InvalidRequest(r) => r.fmt(f),
            Error::LimitExceeded { limit, value, max } => match limit {
                Limit::AddressSpace => {
                    write!(f, "{value} does not fit the address space of this platform")
                }
                _ => write!(f, "{limit} of {value} is over its limit of {max}"),
            },
            Error::FeatureDisabled(name) => {
                write!(f, "feature {name} is not enabled in this build")
            }
            Error::NoAssociatedImage(name) => write!(f, "no associated image {name:?}"),
            Error::Cancelled => f.write_str("the read was cancelled"),
            Error::NotAdmitted => f.write_str("no request slot to spare"),
            Error::Shared(e) => e.fmt(f),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Storage(s) => s.source.as_deref().map(|e| e as _),
            Error::Decode { source, .. } => Some(source.as_ref()),
            Error::Shared(e) => e.source(),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::Io(e)
    }
}

impl From<StorageError> for Error {
    fn from(e: StorageError) -> Error {
        Error::Storage(e)
    }
}

impl From<Corrupt> for Error {
    fn from(c: Corrupt) -> Error {
        Error::Corrupt(c)
    }
}

impl From<InvalidRequest> for Error {
    fn from(r: InvalidRequest) -> Error {
        Error::InvalidRequest(r)
    }
}

/// A `Result` whose error is [`Error`] unless another is given.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// A failed object-store request: its status class, whether the same request may succeed
/// when sent again, and where, redacted.
#[non_exhaustive]
#[derive(Debug)]
pub struct StorageError {
    /// What kind of failure it was.
    pub class: StorageClass,
    /// The same request may succeed when sent again. It follows from the class
    /// ([`StorageClass::is_retryable`]), and is true exactly when [`Error::kind`] is
    /// [`ErrorKind::Retryable`].
    pub retryable: bool,
    /// The object or prefix, without credentials or query.
    pub location: String,
    /// What the store client said, when it said something: its message, without credentials or
    /// query, not its own error type.
    pub source: Option<BoxError>,
}

/// What kind of failure an object-store request met.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StorageClass {
    /// No object at that key.
    NotFound,
    /// Credentials or permissions refused.
    Denied,
    /// The object changed since it was opened (HTTP 412 on `If-Match`, or a reply with another
    /// ETag). The open slide stays on the version it was opened with, so its reads go on failing:
    /// open the slide again to read the new object.
    Changed,
    /// An answer shorter than the range asked.
    ShortRead,
    /// No answer in time.
    Timeout,
    /// A server error (HTTP 5xx), or the connection failed.
    Server,
    /// A request the server refused as wrong (HTTP 4xx other than the above).
    Client,
    /// Any other failure.
    Other,
}

impl StorageClass {
    /// Whether the same request may succeed when sent again: true for a short read, a timeout,
    /// a server error and a failure of no known class.
    #[must_use]
    pub fn is_retryable(self) -> bool {
        self.kind() == ErrorKind::Retryable
    }

    fn kind(self) -> ErrorKind {
        match self {
            StorageClass::NotFound => ErrorKind::NotFound,
            StorageClass::Denied | StorageClass::Client => ErrorKind::Caller,
            StorageClass::Changed => ErrorKind::Changed,
            StorageClass::ShortRead
            | StorageClass::Timeout
            | StorageClass::Server
            | StorageClass::Other => ErrorKind::Retryable,
        }
    }
}

impl StorageError {
    /// A failure of class `class` at `location`, which is redacted here. The class says whether
    /// it is worth trying again.
    pub fn of(class: StorageClass, location: &str) -> StorageError {
        StorageError {
            class,
            retryable: class.is_retryable(),
            location: redact(location).into_owned(),
            source: None,
        }
    }

    /// The same error with `source` as its cause.
    pub fn with_source(mut self, source: impl Into<BoxError>) -> StorageError {
        self.source = Some(source.into());
        self
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.class {
            StorageClass::NotFound => "not found",
            StorageClass::Denied => "access denied",
            StorageClass::Changed => "the object changed since it was opened",
            StorageClass::ShortRead => "short read",
            StorageClass::Timeout => "timed out",
            StorageClass::Server => "server error",
            StorageClass::Client => "request refused",
            StorageClass::Other => "request failed",
        };
        // a source that does not know its location (a blob answering short) names none
        match self.location.as_str() {
            "" => write!(f, "object store: {what}")?,
            location => write!(f, "object store: {location}: {what}")?,
        }
        match &self.source {
            Some(e) => write!(f, ": {e}"),
            None => Ok(()),
        }
    }
}

/// Where a damaged structure is, and what is wrong with it.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Corrupt {
    /// What is wrong with it.
    pub what: CorruptKind,
    /// The blob of the slide holding it (an index in the slide's blobs).
    pub blob: Option<u32>,
    /// Its offset in that blob.
    pub offset: Option<u64>,
    /// The values found in the file, as text for the message. Not stable: do not parse it.
    pub detail: Cow<'static, str>,
}

impl Corrupt {
    /// Damage of kind `what`, at no known place.
    pub fn new(what: CorruptKind, detail: impl Into<Cow<'static, str>>) -> Corrupt {
        Corrupt {
            what,
            blob: None,
            offset: None,
            detail: detail.into(),
        }
    }

    /// The same, located at `offset` of blob `blob`.
    pub fn at(self, blob: u32, offset: u64) -> Corrupt {
        Corrupt {
            blob: Some(blob),
            offset: Some(offset),
            ..self
        }
    }
}

impl fmt::Display for Corrupt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("corrupt file: ")?;
        if self.detail.is_empty() {
            self.what.fmt(f)?;
        } else {
            f.write_str(&self.detail)?;
        }
        match (self.blob, self.offset) {
            (Some(b), Some(o)) => write!(f, " (blob {b}, offset {o})"),
            (Some(b), None) => write!(f, " (blob {b})"),
            (None, Some(o)) => write!(f, " (offset {o})"),
            (None, None) => Ok(()),
        }
    }
}

/// What is wrong with a damaged file.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CorruptKind {
    /// The file ends before a structure it declares.
    Truncated,
    /// An offset, size or count points outside the file or the structure holding it.
    OutOfRange,
    /// Two parts of the file disagree: a tile of the wrong size, levels out of order.
    Inconsistent,
    /// A signature, magic number or version the format requires is not there.
    Unrecognised,
    /// A file name read from the slide leads out of its directory.
    PathOutside,
    /// A read needed more rounds of table loads than `Limits::plan_rounds`: tables that point
    /// at each other.
    PlanLoop,
    /// A decoder or a job panicked on this file.
    Panicked,
    /// Anything else; the detail says what.
    Other,
}

impl fmt::Display for CorruptKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CorruptKind::Truncated => "truncated",
            CorruptKind::OutOfRange => "out of range",
            CorruptKind::Inconsistent => "inconsistent",
            CorruptKind::Unrecognised => "unrecognised structure",
            CorruptKind::PathOutside => "a file name outside the slide",
            CorruptKind::PlanLoop => "tables that point at each other",
            CorruptKind::Panicked => "the read panicked",
            CorruptKind::Other => "damaged",
        })
    }
}

/// The chunk a decode error comes from.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChunkAt {
    /// Index of the image.
    pub image: u16,
    /// Level of that image.
    pub level: u16,
    /// Index of the chunk in that level, row by row.
    pub index: u64,
}

impl fmt::Display for ChunkAt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "chunk {} of level {}, image {}",
            self.index, self.level, self.image
        )
    }
}

/// The codec of an [`Error::Decode`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CodecName {
    /// Baseline and extended JPEG.
    Jpeg,
    /// JPEG 2000.
    J2k,
    /// JPEG XR (Zeiss CZI).
    JpegXr,
    /// LZW (TIFF).
    Lzw,
    /// Deflate, also named zlib.
    Deflate,
    /// PackBits run lengths (TIFF).
    PackBits,
    /// Zstandard.
    Zstd,
    /// DICOM RLE Lossless.
    Rle,
    /// PNG.
    Png,
    /// Windows bitmap.
    Bmp,
    /// WebP.
    Webp,
    /// Philips iSyntax codeblocks.
    Hulsken,
    /// Uncompressed samples.
    Raw,
}

impl fmt::Display for CodecName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CodecName::Jpeg => "JPEG",
            CodecName::J2k => "JPEG 2000",
            CodecName::JpegXr => "JPEG XR",
            CodecName::Lzw => "LZW",
            CodecName::Deflate => "deflate",
            CodecName::PackBits => "PackBits",
            CodecName::Zstd => "Zstandard",
            CodecName::Rle => "RLE",
            CodecName::Png => "PNG",
            CodecName::Bmp => "BMP",
            CodecName::Webp => "WebP",
            CodecName::Hulsken => "Hulsken",
            CodecName::Raw => "uncompressed",
        })
    }
}

/// What a file uses that this library does not read. The detail names it with its values, as
/// in "compression 9".
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Feature {
    /// A compression, codec or transfer syntax.
    Compression(Cow<'static, str>),
    /// A sample layout: bits, samples per pixel, planes, predictor.
    Samples(Cow<'static, str>),
    /// An image layout: several main images, joints, depths.
    Layout(Cow<'static, str>),
    /// Anything else.
    Other(Cow<'static, str>),
}

impl fmt::Display for Feature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Feature::Compression(d)
        | Feature::Samples(d)
        | Feature::Layout(d)
        | Feature::Other(d)) = self;
        f.write_str(d)
    }
}

/// A request that does not fit the slide or the call.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvalidRequest {
    /// `level` is not one of the image's levels.
    #[non_exhaustive]
    Level {
        /// The level asked for.
        level: usize,
        /// How many levels the image has.
        levels: usize,
    },
    /// `image` is not one of the slide's images.
    #[non_exhaustive]
    Image {
        /// The image asked for.
        image: usize,
        /// How many images the slide has.
        images: usize,
    },
    /// The image's pixels do not convert to that output format.
    #[non_exhaustive]
    Format {
        /// The format asked for.
        format: PixelFormat,
    },
    /// The level cannot be decoded at 1/2^`shift` of its resolution.
    #[non_exhaustive]
    Reduce {
        /// The reduction asked for.
        shift: u8,
    },
    /// The caller's buffer does not have the size of the region.
    #[non_exhaustive]
    BufferSize {
        /// Bytes the region needs.
        expected: usize,
        /// Bytes the buffer has.
        actual: usize,
    },
    /// The caller's buffer holds pixels of another format than the request asks for.
    #[non_exhaustive]
    BufferFormat {
        /// The format of the request.
        expected: PixelFormat,
        /// The format of the buffer.
        actual: PixelFormat,
    },
    /// The caller's buffer does not have the width and the height of the request.
    #[non_exhaustive]
    BufferShape {
        /// The width and the height of the request, in pixels.
        expected: (u32, u32),
        /// The width and the height of the buffer, in pixels.
        actual: (u32, u32),
    },
    /// `level` is not one of the Deep Zoom pyramid's levels.
    #[non_exhaustive]
    DeepZoomLevel {
        /// The Deep Zoom level asked for.
        level: usize,
        /// How many levels the pyramid has.
        levels: usize,
    },
    /// The Deep Zoom level has no tile (`col`, `row`): it has `cols` x `rows`.
    #[non_exhaustive]
    DeepZoomTile {
        /// The Deep Zoom level asked for.
        level: usize,
        /// The column asked for.
        col: u64,
        /// The row asked for.
        row: u64,
        /// Columns of the level.
        cols: u64,
        /// Rows of the level.
        rows: u64,
    },
    /// Invalid settings: limits, Deep Zoom options.
    Settings(Cow<'static, str>),
    /// The location is not a path or URL the library understands.
    #[non_exhaustive]
    Location {
        /// The location given, without credentials or query.
        location: String,
        /// Why it was refused.
        reason: Cow<'static, str>,
    },
}

/// `e` says a level does not take a reduced read of a window (its codecs do not decode reduced,
/// or the window holds a chunk the level rebuilds), here or in a read this one waited for: the
/// caller reads the window whole instead.
pub(crate) fn refuses_reduce(e: &Error) -> bool {
    matches!(
        e.root(),
        Error::InvalidRequest(InvalidRequest::Reduce { .. })
    )
}

impl InvalidRequest {
    /// [`InvalidRequest::Location`] for `location`, redacted.
    pub fn location(location: &str, reason: impl Into<Cow<'static, str>>) -> InvalidRequest {
        InvalidRequest::Location {
            location: redact(location).into_owned(),
            reason: reason.into(),
        }
    }
}

impl fmt::Display for InvalidRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InvalidRequest::Level { level, levels } => write!(
                f,
                "level {level} out of range: the image has {levels} levels"
            ),
            InvalidRequest::Image { image, images } => write!(
                f,
                "image {image} out of range: the slide has {images} images"
            ),
            InvalidRequest::Format { format } => {
                write!(f, "the image does not read as {format:?}")
            }
            InvalidRequest::Reduce { shift } => write!(
                f,
                "the level does not decode at 1/2^{shift} of its resolution"
            ),
            InvalidRequest::BufferSize { expected, actual } => {
                write!(f, "buffer of {actual} bytes, the region needs {expected}")
            }
            InvalidRequest::BufferFormat { expected, actual } => write!(
                f,
                "buffer of {actual:?} pixels, the request asks for {expected:?}"
            ),
            InvalidRequest::BufferShape { expected, actual } => write!(
                f,
                "buffer of {}x{} pixels, the request asks for {}x{}",
                actual.0, actual.1, expected.0, expected.1
            ),
            InvalidRequest::DeepZoomLevel { level, levels } => write!(
                f,
                "Deep Zoom level {level} out of range: the pyramid has {levels} levels"
            ),
            InvalidRequest::DeepZoomTile {
                level,
                col,
                row,
                cols,
                rows,
            } => write!(
                f,
                "Deep Zoom tile ({col}, {row}) out of range: level {level} has {cols}x{rows} tiles"
            ),
            InvalidRequest::Settings(s) => write!(f, "settings: {s}"),
            InvalidRequest::Location { location, reason } => {
                write!(f, "invalid location {location}: {reason}")
            }
        }
    }
}

/// A bound a value went past: a field of [`Limits`](super::limits::Limits), the size of a
/// thumbnail, of a piece of metadata, or the address space of the platform.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Limit {
    /// `Limits::read_bytes`.
    ReadBytes,
    /// `Limits::tile_bytes`.
    TileBytes,
    /// `Limits::image_bytes`.
    ImageBytes,
    /// `Limits::decode_pixels`.
    DecodePixels,
    /// `Limits::j2k_decoder_bytes`.
    J2kDecoderBytes,
    /// `Limits::j2k_tiles`.
    J2kTiles,
    /// `Limits::tag_bytes`.
    TagBytes,
    /// `Limits::tiff_entries`.
    TiffEntries,
    /// `Limits::tile_table_bytes`.
    TileTableBytes,
    /// `Limits::planned_tiles`.
    PlannedTiles,
    /// `Limits::plan_rounds`.
    PlanRounds,
    /// `Limits::derive_depth`.
    DeriveDepth,
    /// `Limits::open_requests`.
    OpenRequests,
    /// The most pixels of a Deep Zoom or slide thumbnail, 2^24 (4096 x 4096). It is not a field
    /// of `Limits`: ask for a smaller thumbnail.
    ThumbnailPixels,
    /// `usize` of this platform: a size past 4 GiB on a 32-bit target.
    AddressSpace,
    /// The most bytes of metadata an open reads in one piece, 2^28 (256 MiB). It is fixed: it is
    /// not a field of `Limits`, and no setting raises it. A slide past it does not open.
    MetadataBytes,
}

impl Limit {
    /// The name of the field of `Limits`, or "thumbnail pixels", "metadata bytes" or "address
    /// space", which are not fields of it.
    pub fn name(self) -> &'static str {
        match self {
            Limit::ReadBytes => "read_bytes",
            Limit::TileBytes => "tile_bytes",
            Limit::ImageBytes => "image_bytes",
            Limit::DecodePixels => "decode_pixels",
            Limit::J2kDecoderBytes => "j2k_decoder_bytes",
            Limit::J2kTiles => "j2k_tiles",
            Limit::TagBytes => "tag_bytes",
            Limit::TiffEntries => "tiff_entries",
            Limit::TileTableBytes => "tile_table_bytes",
            Limit::PlannedTiles => "planned_tiles",
            Limit::PlanRounds => "plan_rounds",
            Limit::DeriveDepth => "derive_depth",
            Limit::OpenRequests => "open_requests",
            Limit::ThumbnailPixels => "thumbnail pixels",
            Limit::MetadataBytes => "metadata bytes",
            Limit::AddressSpace => "address space",
        }
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Limit::ThumbnailPixels | Limit::MetadataBytes | Limit::AddressSpace => {
                f.write_str(self.name())
            }
            _ => write!(f, "limits.{}", self.name()),
        }
    }
}

/// [`Error::Corrupt`] of kind `what`.
#[cold]
pub(crate) fn corrupt(what: CorruptKind, detail: impl Into<Cow<'static, str>>) -> Error {
    Error::Corrupt(Corrupt::new(what, detail))
}

/// [`Error::Decode`], from no chunk in particular.
#[cold]
pub(crate) fn decode_err(codec: CodecName, reason: impl Into<BoxError>) -> Error {
    Error::Decode {
        codec,
        at: None,
        source: reason.into(),
    }
}

/// [`Error::Unsupported`].
#[cold]
pub(crate) fn unsupported(container: Container, feature: Feature) -> Error {
    Error::Unsupported { container, feature }
}

/// [`Error::LimitExceeded`].
#[cold]
pub(crate) fn exceeded(limit: Limit, value: u64, max: u64) -> Error {
    Error::LimitExceeded { limit, value, max }
}

/// The panic of a job run off the caller's thread (a decoder bug a hostile slide reaches), as
/// [`Error::Corrupt`]: the read fails, the process and the other reads go on.
#[cold]
pub(crate) fn panicked(payload: Box<dyn Any + Send>) -> Error {
    let msg = match payload.downcast_ref::<&str>() {
        Some(m) => m,
        None => payload.downcast_ref::<String>().map_or("?", String::as_str),
    };
    corrupt(CorruptKind::Panicked, format!("the read panicked: {msg}"))
}

/// Returns [`Error::Corrupt`] of a kind, with a formatted detail:
/// `bail!(Truncated, "tile of {n} bytes")`.
#[allow(unused_macros, reason = "not every build's parsers use it")]
macro_rules! bail {
    ($kind:ident, $($t:tt)*) => {
        return Err($crate::core::error::corrupt(
            $crate::core::error::CorruptKind::$kind,
            format!($($t)*),
        ))
    };
}
#[allow(unused_imports, reason = "not every build's parsers use it")]
pub(crate) use bail;

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync + 'static>() {}

    /// A refusal is seen as one when it reaches a read through a read it waited for, however
    /// deep; any other error is not.
    #[test]
    fn a_refusal_is_seen_through_shared_errors() {
        let refusal = || Error::from(InvalidRequest::Reduce { shift: 1 });
        assert!(refuses_reduce(&refusal()));
        assert!(refuses_reduce(&Error::Shared(Arc::new(refusal()))));
        assert!(refuses_reduce(&Error::Shared(Arc::new(Error::Shared(
            Arc::new(refusal())
        )))));
        let io = || Error::Io(std::io::Error::other("disk"));
        assert!(!refuses_reduce(&io()));
        assert!(!refuses_reduce(&Error::Shared(Arc::new(io()))));
        assert!(!refuses_reduce(&Error::Cancelled));
    }

    /// Errors cross threads, and a shared one is held by every waiter.
    #[test]
    fn errors_are_send_and_sync() {
        assert_send_sync::<Error>();
        assert_send_sync::<Arc<Error>>();
    }

    /// Every codec's name in a decode error, and the message after it.
    #[rstest::rstest]
    #[case::jpeg(CodecName::Jpeg, "JPEG")]
    #[case::j2k(CodecName::J2k, "JPEG 2000")]
    #[case::jpeg_xr(CodecName::JpegXr, "JPEG XR")]
    #[case::lzw(CodecName::Lzw, "LZW")]
    #[case::deflate(CodecName::Deflate, "deflate")]
    #[case::pack_bits(CodecName::PackBits, "PackBits")]
    #[case::zstd(CodecName::Zstd, "Zstandard")]
    #[case::rle(CodecName::Rle, "RLE")]
    #[case::png(CodecName::Png, "PNG")]
    #[case::bmp(CodecName::Bmp, "BMP")]
    #[case::hulsken(CodecName::Hulsken, "Hulsken")]
    fn decode_errors_name_their_codec(#[case] codec: CodecName, #[case] name: &str) {
        assert_eq!(codec.to_string(), name);
        let e = decode_err(codec, "bad stream");
        assert_eq!(e.to_string(), format!("{name} decode error: bad stream"));
        assert_eq!(StdError::source(&e).unwrap().to_string(), "bad stream");
        assert_eq!(e.kind(), ErrorKind::BadInput);
    }

    /// Every variant's message: the wording callers may show or log.
    #[rstest::rstest]
    #[case::not_found(Error::not_found("x.svs"), "not found: x.svs")]
    #[case::unknown_format(Error::unknown_format("x.bin"), "unknown slide format: x.bin")]
    #[case::unsupported(
        unsupported(Container::Tiff, Feature::Compression("compression 9".into())),
        "TIFF: unsupported compression 9"
    )]
    #[case::corrupt(corrupt(CorruptKind::Truncated, "short"), "corrupt file: short")]
    #[case::corrupt_located(Error::Corrupt(Corrupt::new(CorruptKind::Truncated, "short").at(2, 4096)), "corrupt file: short (blob 2, offset 4096)")]
    #[case::corrupt_no_detail(
        corrupt(CorruptKind::PlanLoop, ""),
        "corrupt file: tables that point at each other"
    )]
    #[case::decode_at(Error::Decode { codec: CodecName::Jpeg, at: Some(ChunkAt { image: 0, level: 2, index: 17 }), source: "bad marker".into() }, "JPEG decode error: bad marker (chunk 17 of level 2, image 0)")]
    #[case::level(Error::InvalidRequest(InvalidRequest::Level { level: 3, levels: 1 }), "level 3 out of range: the image has 1 levels")]
    #[case::image(Error::InvalidRequest(InvalidRequest::Image { image: 2, images: 1 }), "image 2 out of range: the slide has 1 images")]
    #[case::format(Error::InvalidRequest(InvalidRequest::Format { format: PixelFormat::Gray16 }), "the image does not read as Gray16")]
    #[case::reduce(Error::InvalidRequest(InvalidRequest::Reduce { shift: 2 }), "the level does not decode at 1/2^2 of its resolution")]
    #[case::buffer_format(Error::InvalidRequest(InvalidRequest::BufferFormat { expected: PixelFormat::Rgb8, actual: PixelFormat::Rgba8 }), "buffer of Rgba8 pixels, the request asks for Rgb8")]
    #[case::buffer_shape(Error::InvalidRequest(InvalidRequest::BufferShape { expected: (128, 256), actual: (256, 128) }), "buffer of 256x128 pixels, the request asks for 128x256")]
    #[case::thumbnail(
        exceeded(Limit::ThumbnailPixels, 300, 256),
        "thumbnail pixels of 300 is over its limit of 256"
    )]
    #[case::buffer(Error::InvalidRequest(InvalidRequest::BufferSize { expected: 12, actual: 3 }), "buffer of 3 bytes, the region needs 12")]
    #[case::dz_level(Error::InvalidRequest(InvalidRequest::DeepZoomLevel { level: 20, levels: 18 }), "Deep Zoom level 20 out of range: the pyramid has 18 levels")]
    #[case::dz_tile(Error::InvalidRequest(InvalidRequest::DeepZoomTile { level: 2, col: 4, row: 5, cols: 4, rows: 9 }), "Deep Zoom tile (4, 5) out of range: level 2 has 4x9 tiles")]
    #[case::settings(Error::InvalidRequest(InvalidRequest::Settings("x".into())), "settings: x")]
    #[case::location(
        Error::InvalidRequest(InvalidRequest::location("ftp://h/x", "unknown scheme")),
        "invalid location ftp://h/x: unknown scheme"
    )]
    #[case::limit(
        exceeded(Limit::TileBytes, 300, 256),
        "limits.tile_bytes of 300 is over its limit of 256"
    )]
    #[case::metadata(
        exceeded(Limit::MetadataBytes, 300, 256),
        "metadata bytes of 300 is over its limit of 256"
    )]
    #[case::address_space(exceeded(Limit::AddressSpace, 1 << 32, u64::from(u32::MAX)), "4294967296 does not fit the address space of this platform")]
    #[case::feature(
        Error::FeatureDisabled("s3"),
        "feature s3 is not enabled in this build"
    )]
    #[case::associated(Error::NoAssociatedImage("label".into()), "no associated image \"label\"")]
    #[case::cancelled(Error::Cancelled, "the read was cancelled")]
    #[case::not_admitted(Error::NotAdmitted, "no request slot to spare")]
    fn messages(#[case] e: Error, #[case] want: &str) {
        assert_eq!(e.to_string(), want);
        if !matches!(e, Error::Decode { .. }) {
            assert!(StdError::source(&e).is_none());
        }
    }

    /// What a caller can do, for every variant.
    #[rstest::rstest]
    #[case::not_found(Error::not_found("x"), ErrorKind::NotFound)]
    #[case::io_not_found(std::io::Error::from(std::io::ErrorKind::NotFound).into(), ErrorKind::NotFound)]
    #[case::io_denied(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(), ErrorKind::Caller)]
    #[case::io_eof(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into(), ErrorKind::BadInput)]
    #[case::io_other(std::io::Error::other("disk on fire").into(), ErrorKind::Retryable)]
    #[case::io_not_a_file(std::io::Error::from(std::io::ErrorKind::InvalidInput).into(), ErrorKind::BadInput)]
    #[case::io_not_a_directory(std::io::Error::from(std::io::ErrorKind::NotADirectory).into(), ErrorKind::BadInput)]
    #[case::io_interrupted(std::io::Error::from(std::io::ErrorKind::Interrupted).into(), ErrorKind::Retryable)]
    #[case::storage_not_found(StorageError::of(StorageClass::NotFound, "s3://b/k").into(), ErrorKind::NotFound)]
    #[case::storage_denied(StorageError::of(StorageClass::Denied, "s3://b/k").into(), ErrorKind::Caller)]
    #[case::storage_client(StorageError::of(StorageClass::Client, "s3://b/k").into(), ErrorKind::Caller)]
    #[case::storage_changed(StorageError::of(StorageClass::Changed, "s3://b/k").into(), ErrorKind::Changed)]
    #[case::storage_server(StorageError::of(StorageClass::Server, "s3://b/k").into(), ErrorKind::Retryable)]
    #[case::storage_other(StorageError::of(StorageClass::Other, "s3://b/k").into(), ErrorKind::Retryable)]
    #[case::storage_timeout(StorageError::of(StorageClass::Timeout, "s3://b/k").into(), ErrorKind::Retryable)]
    #[case::storage_short(StorageError::of(StorageClass::ShortRead, "s3://b/k").into(), ErrorKind::Retryable)]
    #[case::unknown_format(Error::unknown_format("x"), ErrorKind::Unsupported)]
    #[case::unsupported(unsupported(Container::Dicom, Feature::Other("x".into())), ErrorKind::Unsupported)]
    #[case::feature(Error::FeatureDisabled("s3"), ErrorKind::Unsupported)]
    #[case::corrupt(corrupt(CorruptKind::OutOfRange, "x"), ErrorKind::BadInput)]
    #[case::panicked(panicked(Box::new("boom")), ErrorKind::Internal)]
    #[case::decode(decode_err(CodecName::Png, "x"), ErrorKind::BadInput)]
    #[case::read_bytes(exceeded(Limit::ReadBytes, 2, 1), ErrorKind::Caller)]
    #[case::planned_tiles(exceeded(Limit::PlannedTiles, 2, 1), ErrorKind::Caller)]
    #[case::thumbnail(exceeded(Limit::ThumbnailPixels, 2, 1), ErrorKind::Caller)]
    #[case::metadata(exceeded(Limit::MetadataBytes, 2, 1), ErrorKind::BadInput)]
    #[case::tile_bytes(exceeded(Limit::TileBytes, 2, 1), ErrorKind::BadInput)]
    #[case::address_space(exceeded(Limit::AddressSpace, 2, 1), ErrorKind::BadInput)]
    #[case::request(InvalidRequest::Reduce { shift: 1 }.into(), ErrorKind::Caller)]
    #[case::associated(Error::NoAssociatedImage("x".into()), ErrorKind::Caller)]
    #[case::cancelled(Error::Cancelled, ErrorKind::Caller)]
    #[case::not_admitted(Error::NotAdmitted, ErrorKind::Caller)]
    fn kinds(#[case] e: Error, #[case] want: ErrorKind) {
        assert_eq!(e.kind(), want);
        assert_eq!(Error::Shared(Arc::new(e)).kind(), want);
    }

    /// A shared error says what the error it shares says, and gives the same source.
    #[test]
    fn shared_errors_forward_to_the_error_they_share() {
        let inner = Arc::new(Error::Io(std::io::Error::other("disk on fire")));
        let shared = Error::Shared(inner.clone());
        assert_eq!(shared.to_string(), "I/O error: disk on fire");
        assert_eq!(
            StdError::source(&shared).unwrap().to_string(),
            "disk on fire"
        );
        let twice = Error::Shared(Arc::new(Error::Shared(inner)));
        assert_eq!(twice.to_string(), "I/O error: disk on fire");
        assert_eq!(twice.kind(), ErrorKind::Retryable);
    }

    /// The root is the error out of every layer that shares it, and any other error itself.
    #[test]
    fn root_is_the_error_out_of_its_shared_layers() {
        let denied: Error = StorageError::of(StorageClass::Denied, "s3://b/k").into();
        let twice = Error::Shared(Arc::new(Error::Shared(Arc::new(denied))));
        assert!(matches!(twice.root(), Error::Storage(s) if s.class == StorageClass::Denied));
        assert!(matches!(Error::Cancelled.root(), Error::Cancelled));
    }

    /// The bytes of a replaced file are as unreadable as those of a storage that fails; an error
    /// of the file or of the caller is another matter.
    #[test]
    fn a_replaced_file_counts_as_a_failure_of_the_storage() {
        let of = |class| Error::from(StorageError::of(class, "s3://b/k"));
        assert!(of(StorageClass::Changed).storage_failed());
        assert!(Error::Shared(Arc::new(of(StorageClass::Changed))).storage_failed());
        assert!(of(StorageClass::Timeout).storage_failed());
        assert!(!of(StorageClass::NotFound).storage_failed());
        assert!(!of(StorageClass::Denied).storage_failed());
        assert!(!corrupt(CorruptKind::Truncated, "x").storage_failed());
    }

    /// The variants wrapping another error give it as their source.
    #[test]
    fn storage_and_io_errors_carry_their_source() {
        let storage: Error = StorageError::of(StorageClass::Timeout, "s3://b/k")
            .with_source("no answer in 30 s")
            .into();
        assert_eq!(
            storage.to_string(),
            "object store: s3://b/k: timed out: no answer in 30 s"
        );
        assert_eq!(
            StdError::source(&storage).unwrap().to_string(),
            "no answer in 30 s"
        );
        let io = Error::Io(std::io::Error::other("disk on fire"));
        assert_eq!(io.to_string(), "I/O error: disk on fire");
        assert_eq!(StdError::source(&io).unwrap().to_string(), "disk on fire");
    }

    /// Locations lose their credentials and queries in every error that names one.
    #[test]
    fn locations_are_redacted() {
        let url = "https://user:secret@host/x.svs?X-Amz-Signature=abc";
        for e in [
            Error::not_found(url),
            Error::unknown_format(url),
            StorageError::of(StorageClass::Denied, url).into(),
            InvalidRequest::location(url, "unknown scheme").into(),
        ] {
            let msg = e.to_string();
            assert!(msg.contains("https://host/x.svs"), "{msg}");
            assert!(
                !msg.contains("secret") && !msg.contains("Signature"),
                "{msg}"
            );
        }
    }

    /// Every storage class has its own wording, and the field and the kind agree on whether to
    /// try again.
    #[rstest::rstest]
    #[case::not_found(StorageClass::NotFound, "not found", false)]
    #[case::denied(StorageClass::Denied, "access denied", false)]
    #[case::changed(StorageClass::Changed, "the object changed since it was opened", false)]
    #[case::short(StorageClass::ShortRead, "short read", true)]
    #[case::timeout(StorageClass::Timeout, "timed out", true)]
    #[case::server(StorageClass::Server, "server error", true)]
    #[case::client(StorageClass::Client, "request refused", false)]
    #[case::other(StorageClass::Other, "request failed", true)]
    fn storage_classes(#[case] class: StorageClass, #[case] what: &str, #[case] retryable: bool) {
        let e = StorageError::of(class, "s3://b/k");
        assert_eq!(e.to_string(), format!("object store: s3://b/k: {what}"));
        assert_eq!(e.retryable, retryable);
        assert_eq!(Error::from(e).kind() == ErrorKind::Retryable, retryable);
        let e = StorageError::of(class, "").with_source("x");
        assert_eq!(e.to_string(), format!("object store: {what}: x"));
    }

    /// A panic payload of any type becomes a `Corrupt` error naming it when it is a string.
    #[rstest::rstest]
    #[case::str(Box::new("boom"), "the read panicked: boom")]
    #[case::string(Box::new(String::from("bang")), "the read panicked: bang")]
    #[case::other(Box::new(42u32), "the read panicked: ?")]
    fn panics_become_corrupt_errors(#[case] payload: Box<dyn Any + Send>, #[case] want: &str) {
        match panicked(payload) {
            Error::Corrupt(c) => {
                assert_eq!(c.what, CorruptKind::Panicked);
                assert_eq!(c.detail, want);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn bail_returns_a_corrupt_error_of_its_kind() {
        fn f(n: u32) -> Result<()> {
            bail!(Inconsistent, "tile of {n} bytes");
        }
        match f(7) {
            Err(Error::Corrupt(c)) => {
                assert_eq!(c.what, CorruptKind::Inconsistent);
                assert_eq!(c.detail, "tile of 7 bytes");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn limits_are_named_by_their_field() {
        assert_eq!(Limit::DecodePixels.to_string(), "limits.decode_pixels");
        assert_eq!(Limit::AddressSpace.to_string(), "address space");
        assert_eq!(Limit::OpenRequests.name(), "open_requests");
    }

    /// A limit keeps its number (`limit as u32`) from one release to the next: new ones go last.
    #[test]
    fn limits_keep_their_numbers() {
        let last = [
            Limit::ThumbnailPixels,
            Limit::AddressSpace,
            Limit::MetadataBytes,
        ];
        assert_eq!(last.map(|l| l as u32), [13, 14, 15]);
    }
}
