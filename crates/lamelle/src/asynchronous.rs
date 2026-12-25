include!("handles.rs");

use crate::{Order, ReadStream};

impl Slide {
    /// Opens a slide on the default engine, [`Engine::global`].
    ///
    /// # Errors
    ///
    /// The slide does not exist, its format is not one lamelle reads, it is damaged or past a
    /// limit, or its storage failed: see [`Error::kind`](crate::Error::kind). Or the default
    /// engine cannot start its threads.
    pub async fn open(location: impl crate::Source) -> Result<Self> {
        Engine::start_global()?.open(location).await
    }

    /// The pixels of the associated image `name` ([`Slide::associated`]), in RGB. They are not
    /// cached.
    ///
    /// # Errors
    ///
    /// The slide has no image of that name, or it cannot be read or decoded.
    pub async fn read_associated(&self, name: &str) -> Result<Image> {
        self.0.read_associated_async(name).await
    }

    /// The areas of `level` that hold data, in that level's pixels: the whole level when the
    /// format does not tell.
    ///
    /// # Errors
    ///
    /// The slide has no such level, or its tables cannot be read.
    pub async fn data_regions(&self, level: usize) -> Result<Vec<Region>> {
        self.0.data_regions_async(level).await
    }

    /// [`Slide::data_regions`] of image `image` of [`Slide::images`].
    ///
    /// # Errors
    ///
    /// As [`Slide::data_regions`], or the slide has no such image.
    pub async fn image_data_regions(&self, image: usize, level: usize) -> Result<Vec<Region>> {
        self.0.image_data_regions_async(image, level).await
    }

    /// The bytes of the slide's ICC colour profile, `None` when it has none. Pixels are returned
    /// as stored: lamelle never applies the profile.
    ///
    /// # Errors
    ///
    /// The profile cannot be read.
    pub async fn icc_profile(&self) -> Result<Option<Bytes>> {
        self.0.icc_profile_async().await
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
    pub async fn read(&self, request: ReadRequest) -> Result<Image> {
        self.0.read_async(request.0).await
    }

    /// [`Slide::read`] into a buffer of yours: the pixels are written straight into `out`, in the
    /// format and size of its layout.
    ///
    /// # Errors
    ///
    /// As [`Slide::read`], or the width, the height or the pixel format of `out` is not the
    /// request's. After a read that fails, `out` may hold some of the pixels.
    pub async fn read_into(&self, request: ReadRequest, out: &mut (dyn Sink + Send)) -> Result<()> {
        self.0.read_into_async(request.0, out).await
    }

    /// Reads every window of `requests`, a list known in advance, and gives the images one by one:
    /// each request gives exactly one [`StreamedRead`](crate::StreamedRead), its error when it
    /// fails, and the others go on. The whole list is taken at the call.
    ///
    /// Nothing is read before the first [`ReadStream::next`], several windows are read at once, and
    /// none starts while nobody asks for an image: those already started end, and wait. The guide says
    /// what memory they use. Dropping the stream cancels what is left: a store gets no new request,
    /// unless another read waits for one of its tiles.
    ///
    /// ```no_run
    /// # async fn f(slide: lamelle::Slide) -> lamelle::Result<()> {
    /// use lamelle::{Order, ReadRequest};
    /// let patch = ReadRequest::builder().level(0).size(224, 224);
    /// let list = (0..100).map(|col| patch.clone().location(col * 224, 0).build());
    /// let mut reads = slide.read_stream(list, Order::Unordered);
    /// while let Some(read) = reads.next().await {
    ///     let _ = (read.index, read.image?);
    /// }
    /// # Ok(()) }
    /// ```
    #[must_use = "a stream reads nothing until it is asked for its first image"]
    pub fn read_stream(
        &self,
        requests: impl IntoIterator<Item = ReadRequest>,
        order: Order,
    ) -> ReadStream {
        ReadStream::new(&self.0, requests, order)
    }

    /// Whether [`Slide::read`] of `request` would paint any data. `false` means that the window is
    /// only background, so a viewer or a training set can skip it. The pixel format is ignored.
    /// It costs as much as [`Slide::data_regions`].
    ///
    /// # Errors
    ///
    /// As [`Slide::data_regions`], or the slide has no such image.
    pub async fn has_data(&self, request: ReadRequest) -> Result<bool> {
        self.0.has_data_of_async(request.0).await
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
    pub async fn thumbnail(&self, width: u32, height: u32) -> Result<Image> {
        self.0.thumbnail_async(width, height).await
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
    pub async fn tile(&self, level: usize, col: u64, row: u64) -> Result<Image> {
        self.0.tile_async(level, col, row).await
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
    pub async fn thumbnail(&self, width: u32, height: u32) -> Result<Image> {
        self.0.thumbnail_async(width, height).await
    }
}
