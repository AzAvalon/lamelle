include!("handles.rs");

impl Slide {
    /// Opens a slide on the default engine, [`Engine::global`].
    ///
    /// # Errors
    ///
    /// The slide does not exist, its format is not one lamelle reads, it is damaged or past a
    /// limit, or its storage failed: see [`Error::kind`](crate::Error::kind).
    pub fn open(location: impl crate::Source) -> Result<Self> {
        Engine::global().open_blocking(location)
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
    /// its samples do not convert to, a window past [`Limits::read_bytes`]), or its data cannot
    /// be read or decoded.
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
    /// As [`Slide::read`], or the layout of `out` does not match the request. `out` may then
    /// hold some of the pixels.
    pub fn read_into(&self, request: ReadRequest, out: &mut dyn Sink) -> Result<()> {
        self.0.read_into(request.0, out)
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
    /// # Errors
    ///
    /// A side of 0 or too large, or a level that cannot be read or decoded.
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
    /// The pyramid has no such tile, or its region cannot be read or decoded.
    pub fn tile(&self, level: usize, col: u64, row: u64) -> Result<Image> {
        self.0.tile(level, col, row)
    }

    /// The whole pyramid in its pixel format, as large as fits in `width` x `height`, its aspect
    /// ratio kept.
    ///
    /// # Errors
    ///
    /// A side of 0 or too large, or a level that cannot be read or decoded.
    pub fn thumbnail(&self, width: u32, height: u32) -> Result<Image> {
        self.0.thumbnail(width, height)
    }
}

#[cfg(feature = "object-store")]
impl Slide {
    /// Opens the slide at `path` of a store client of yours, on the default engine.
    ///
    /// # Errors
    ///
    /// As [`Engine::open_blocking`], or `path` is not a valid object path.
    pub fn open_store(
        store: std::sync::Arc<dyn object_store::ObjectStore>,
        path: &str,
    ) -> Result<Self> {
        Engine::global().open_store_blocking(store, path)
    }
}
