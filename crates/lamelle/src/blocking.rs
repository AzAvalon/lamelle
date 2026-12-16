include!("handles.rs");

impl Engine {
    /// Open a slide with default preferences.
    pub fn open(&self, location: impl Into<Location>) -> Result<Slide> {
        self.0.open(location).map(Slide)
    }

    /// Open a slide with its own preferences, without changing other handles.
    pub fn open_with(&self, location: impl Into<Location>, options: OpenOptions) -> Result<Slide> {
        self.0.open_with(location, options).map(Slide)
    }
}

impl Slide {
    /// Open with the default engine.
    pub fn open(location: impl Into<Location>) -> Result<Self> {
        lamelle_core::Slide::open(location).map(Self)
    }

    /// Read an associated image by name.
    pub fn read_associated(&self, name: &str) -> Result<Image> {
        self.0.read_associated(name)
    }

    /// Rectangles of the level containing data.
    pub fn data_regions(&self, level: usize) -> Result<Vec<Region>> {
        self.0.data_regions(level)
    }

    /// Embedded colour profile, if present.
    pub fn icc_profile(&self) -> Result<Option<Bytes>> {
        self.0.icc_profile()
    }

    /// Read a window. Missing pixels are background in RGB and transparent in RGBA.
    pub fn read(&self, request: impl Into<ReadRequest>) -> Result<Image> {
        self.0.read(request)
    }

    /// Write pixels directly into the caller's sink.
    pub fn read_into(&self, request: impl Into<ReadRequest>, out: &mut dyn Sink) -> Result<()> {
        self.0.read_into(request, out)
    }

    /// Does this window intersect any data on the level?
    pub fn has_data(&self, level: usize, x: i64, y: i64, w: u64, h: u64) -> Result<bool> {
        self.0.has_data(level, x, y, w, h)
    }

    /// Fit a thumbnail within the given bounds.
    #[cfg(feature = "deepzoom")]
    pub fn thumbnail(&self, width: u32, height: u32) -> Result<Image> {
        self.0.thumbnail(width, height)
    }
}

#[cfg(feature = "deepzoom")]
impl DeepZoom {
    /// Read a tile, including any configured overlap.
    pub fn tile(&self, level: usize, col: u64, row: u64) -> Result<Image> {
        self.0.tile(level, col, row)
    }

    /// Fit a thumbnail within the given bounds.
    pub fn thumbnail(&self, width: u32, height: u32) -> Result<Image> {
        self.0.thumbnail(width, height)
    }
}

#[cfg(feature = "object-store")]
impl Slide {
    /// Open an object using an existing store client.
    pub fn open_store(
        store: std::sync::Arc<dyn object_store::ObjectStore>,
        path: &str,
    ) -> Result<Self> {
        lamelle_core::Slide::open_store(store, path).map(Self)
    }
}
