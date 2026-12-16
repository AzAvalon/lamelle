include!("handles.rs");

impl Engine {
    /// Open a slide with default preferences.
    pub async fn open(&self, location: impl Into<Location>) -> Result<Slide> {
        self.0.open_async(location).await.map(Slide)
    }

    /// Open a slide with its own preferences, without changing other handles.
    pub async fn open_with(
        &self,
        location: impl Into<Location>,
        options: OpenOptions,
    ) -> Result<Slide> {
        self.0.open_with_async(location, options).await.map(Slide)
    }
}

impl Slide {
    /// Open with the default engine.
    pub async fn open(location: impl Into<Location>) -> Result<Self> {
        lamelle_core::Slide::open_async(location).await.map(Self)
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
    pub async fn read(&self, request: impl Into<ReadRequest>) -> Result<Image> {
        self.0.read_async(request).await
    }

    /// Write pixels directly into the caller's sink.
    pub async fn read_into(
        &self,
        request: impl Into<ReadRequest>,
        out: &mut (dyn Sink + Send),
    ) -> Result<()> {
        self.0.read_into_async(request, out).await
    }

    /// Does this window intersect any data on the level?
    pub async fn has_data(&self, level: usize, x: i64, y: i64, w: u64, h: u64) -> Result<bool> {
        self.0.has_data_async(level, x, y, w, h).await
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

#[cfg(all(feature = "object-store", not(target_arch = "wasm32")))]
#[path = "native.rs"]
mod native;
