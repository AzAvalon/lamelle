include!("handles.rs");

use futures_core::Stream;

use crate::{Order, StreamedRead, stream::streamed};

/// The images of a list of windows, from [`Slide::read_stream`].
#[derive(Debug)]
pub struct ReadStream(crate::ReadStream);

impl Iterator for ReadStream {
    type Item = StreamedRead;

    fn next(&mut self) -> Option<StreamedRead> {
        self.0.0.next_blocking().map(streamed)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        Stream::size_hint(&self.0)
    }
}

impl ExactSizeIterator for ReadStream {}

impl std::iter::FusedIterator for ReadStream {}

impl Slide {
    /// Opens a slide on the default engine, [`Engine::global`].
    ///
    /// # Errors
    ///
    /// The slide does not exist, its format is not one lamelle reads, it is damaged or past a
    /// limit, or its storage failed: see [`Error::kind`](crate::Error::kind). Or the default
    /// engine cannot start its threads.
    pub fn open(location: impl crate::Source) -> Result<Self> {
        Engine::start_global()?.open_blocking(location)
    }

    /// The pixels of the associated image `name` ([`Slide::associated`]), in RGB. They are not
    /// cached.
    ///
    /// # Errors
    ///
    /// The slide has no image of that name, or it cannot be read or decoded.
    pub fn read_associated(&self, name: &str) -> Result<Image> {
        self.0.read_associated(name)
    }

    /// The areas of `level` that hold data, in that level's pixels: the whole level when the
    /// format does not tell.
    ///
    /// # Errors
    ///
    /// The slide has no such level, or its tables cannot be read.
    pub fn data_regions(&self, level: usize) -> Result<Vec<Region>> {
        self.0.data_regions(level)
    }

    /// [`Slide::data_regions`] of image `image` of [`Slide::images`].
    ///
    /// # Errors
    ///
    /// As [`Slide::data_regions`], or the slide has no such image.
    pub fn image_data_regions(&self, image: usize, level: usize) -> Result<Vec<Region>> {
        self.0.image_data_regions(image, level)
    }

    /// The bytes of the slide's ICC colour profile, `None` when it has none. Pixels are returned
    /// as stored: lamelle never applies the profile.
    ///
    /// # Errors
    ///
    /// The profile cannot be read.
    pub fn icc_profile(&self) -> Result<Option<Bytes>> {
        self.0.icc_profile()
    }

    /// Reads a window of one level. Pixels the slide does not have, inside the level or past its
    /// edges, are the background colour in RGB and transparent in RGBA and BGRA.
    ///
    /// # Errors
    ///
    /// The request does not fit the slide (a level or an image it does not have, a pixel format
    /// its samples do not convert to, a window past [`Limits::read_bytes`], a `reduce` the level
    /// does not decode at), or its data cannot be read or decoded.
    ///
    /// [`Limits::read_bytes`]: crate::config::Limits::read_bytes
    pub fn read(&self, request: ReadRequest) -> Result<Image> {
        self.0.read(request.0)
    }

    /// [`Slide::read`] into a buffer of yours: the pixels are written straight into `out`, in the
    /// format and size of its layout.
    ///
    /// # Errors
    ///
    /// As [`Slide::read`], or the width, the height or the pixel format of `out` is not the
    /// request's. After a read that fails, `out` may hold some of the pixels.
    pub fn read_into(&self, request: ReadRequest, out: &mut dyn Sink) -> Result<()> {
        self.0.read_into(request.0, out)
    }

    /// Reads every window of `requests`, a list known in advance, and gives the images one by one:
    /// each request gives exactly one [`StreamedRead`], its error when it fails, and the others go
    /// on. The whole list is taken at the call.
    ///
    /// Nothing is read before the first image is asked for, several windows are read at once on the
    /// threads of the engine, and none starts while nobody asks for an image: those already started
    /// end, and wait. The guide says what memory they use. Dropping the iterator cancels what is left.
    #[must_use = "an iterator reads nothing until it is asked for its first image"]
    pub fn read_stream(
        &self,
        requests: impl IntoIterator<Item = ReadRequest>,
        order: Order,
    ) -> ReadStream {
        ReadStream(crate::ReadStream::new(&self.0, requests, order))
    }

    /// Whether [`Slide::read`] of `request` would paint any data. `false` means that the window is
    /// only background, so a viewer or a training set can skip it. The pixel format is ignored.
    /// It costs as much as [`Slide::data_regions`].
    ///
    /// # Errors
    ///
    /// As [`Slide::data_regions`], or the slide has no such image.
    pub fn has_data(&self, request: ReadRequest) -> Result<bool> {
        self.0.has_data_of(request.0)
    }

    /// The whole slide in RGB, as large as fits in `width` x `height`, its aspect ratio kept.
    ///
    /// It is resized from the smallest level that is large enough, which is read whole. A slide
    /// without small levels has only its full resolution to read: for a large one, this passes
    /// [`Limits::read_bytes`] and fails, however small the thumbnail. A [`DeepZoom`] made with
    /// [`composed_levels(true)`](crate::DeepZoomOptions::composed_levels) reads such a slide in
    /// blocks, in little memory, and its [`DeepZoom::thumbnail`] succeeds; its pixels differ
    /// slightly.
    ///
    /// # Errors
    ///
    /// A side of 0, a thumbnail of more than
    /// [`MAX_THUMBNAIL_PIXELS`](crate::deepzoom::MAX_THUMBNAIL_PIXELS) pixels, a level to read
    /// past [`Limits::read_bytes`], or a level that cannot be read or decoded.
    ///
    /// [`Limits::read_bytes`]: crate::config::Limits::read_bytes
    #[cfg(feature = "deepzoom")]
    pub fn thumbnail(&self, width: u32, height: u32) -> Result<Image> {
        self.0.thumbnail(width, height)
    }
}

#[cfg(feature = "deepzoom")]
impl DeepZoom {
    /// Tile (`col`, `row`) of `level`, with its overlap.
    ///
    /// # Errors
    ///
    /// The pyramid has no such tile, or its region cannot be read or decoded. Without
    /// [`composed_levels`](crate::DeepZoomOptions::composed_levels), a tile of a small level of a
    /// slide without small levels reads a large region of the slide, and fails past
    /// [`Limits::read_bytes`](crate::config::Limits::read_bytes).
    pub fn tile(&self, level: usize, col: u64, row: u64) -> Result<Image> {
        self.0.tile(level, col, row)
    }

    /// The whole pyramid in its pixel format, as large as fits in `width` x `height`, its aspect
    /// ratio kept.
    ///
    /// # Errors
    ///
    /// A side of 0, a thumbnail of more than
    /// [`MAX_THUMBNAIL_PIXELS`](crate::deepzoom::MAX_THUMBNAIL_PIXELS) pixels, or a level that
    /// cannot be read or decoded. Without
    /// [`composed_levels`](crate::DeepZoomOptions::composed_levels), also a level to read past
    /// [`Limits::read_bytes`](crate::config::Limits::read_bytes), as for [`Slide::thumbnail`].
    pub fn thumbnail(&self, width: u32, height: u32) -> Result<Image> {
        self.0.thumbnail(width, height)
    }
}

#[cfg(feature = "object-store")]
impl Slide {
    /// Opens the slide at `path` of a store client of yours, on the default engine. `path` is the
    /// key of the object as it is, not percent-encoded; `/` at its start is left out.
    ///
    /// # Errors
    ///
    /// As [`Slide::open`], or `path` is not a valid object path.
    pub fn open_store(
        store: std::sync::Arc<dyn object_store::ObjectStore>,
        path: &str,
    ) -> Result<Self> {
        Engine::start_global()?.open_store_blocking(store, path)
    }
}
