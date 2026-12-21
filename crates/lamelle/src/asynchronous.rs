include!("handles.rs");

impl Slide {
    /// Open with the default engine.
    pub async fn open(location: impl crate::Source) -> Result<Self> {
        Engine::global().open(location).await
    }

    /// Read an associated image by name.
    pub async fn read_associated(&self, name: &str) -> Result<Image> {
        self.0.read_associated_async(name).await
    }

    /// Rectangles of the level containing data.
    pub async fn data_regions(&self, level: usize) -> Result<Vec<Region>> {
        self.0.data_regions_async(level).await
    }

    /// Embedded colour profile, if present.
    pub async fn icc_profile(&self) -> Result<Option<Bytes>> {
        self.0.icc_profile_async().await
    }

    /// Read a window. Missing pixels are background in RGB and transparent in RGBA.
    pub async fn read(&self, request: ReadRequest) -> Result<Image> {
        self.0.read_async(request.0).await
    }

    /// Write pixels directly into the caller's sink.
    pub async fn read_into(&self, request: ReadRequest, out: &mut (dyn Sink + Send)) -> Result<()> {
        self.0.read_into_async(request.0, out).await
    }

    /// Would this read paint any data? `false` means the window is background only (blank
    /// tiles of a viewer, patches of a training set): a read to skip. The window is placed as
    /// [`Slide::read`] places it; the pixel format is ignored. Same cost as
    /// [`Slide::data_regions`].
    ///
    /// Data regions describe the main image: a request with another `image` is an error.
    pub async fn has_data(&self, request: ReadRequest) -> Result<bool> {
        self.0.has_data_of_async(request.0).await
    }

    /// Fit a thumbnail within the given bounds.
    #[cfg(feature = "deepzoom")]
    pub async fn thumbnail(&self, width: u32, height: u32) -> Result<Image> {
        self.0.thumbnail_async(width, height).await
    }
}

#[cfg(feature = "deepzoom")]
impl DeepZoom {
    /// Read a tile, including any configured overlap.
    pub async fn tile(&self, level: usize, col: u64, row: u64) -> Result<Image> {
        self.0.tile_async(level, col, row).await
    }

    /// Fit a thumbnail within the given bounds.
    pub async fn thumbnail(&self, width: u32, height: u32) -> Result<Image> {
        self.0.thumbnail_async(width, height).await
    }
}
