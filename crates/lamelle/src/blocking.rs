include!("handles.rs");

impl Slide {
    /// Open with the default engine.
    pub fn open(location: impl AsRef<Path>) -> Result<Self> {
        Engine::global().open_blocking(location)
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
    pub fn read(&self, request: ReadRequest) -> Result<Image> {
        self.0.read(request.0)
    }

    /// Collect a finite input in order, returning the first error in input order.
    pub fn read_batch(
        &self,
        requests: impl IntoIterator<Item = ReadRequest>,
    ) -> Result<Vec<Image>> {
        self.read_batch_with(requests, StreamOptions::default())
    }

    /// Like [`Self::read_batch`] with a custom read window. The vector retains all outputs.
    pub fn read_batch_with(
        &self,
        requests: impl IntoIterator<Item = ReadRequest>,
        options: StreamOptions,
    ) -> Result<Vec<Image>> {
        self.read_stream_with(requests, options).collect()
    }

    /// Lazily yield one result per input, in order, including duplicates and errors.
    pub fn read_stream<I: IntoIterator<Item = ReadRequest>>(
        &self,
        requests: I,
    ) -> impl Iterator<Item = Result<Image>> + use<I> {
        self.read_stream_with(requests, StreamOptions::default())
    }

    /// Like [`Self::read_stream`] with a custom read window. Drop to stop early.
    pub fn read_stream_with<I: IntoIterator<Item = ReadRequest>>(
        &self,
        requests: I,
        options: StreamOptions,
    ) -> impl Iterator<Item = Result<Image>> + use<I> {
        self.0
            .read_stream_with(Requests(requests.into_iter()), options.into_core())
            .blocking()
    }

    /// Lazily yield results with their zero-based input indices, including errors.
    /// Ready items may pass slower predecessors.
    pub fn read_stream_unordered<I: IntoIterator<Item = ReadRequest>>(
        &self,
        requests: I,
    ) -> impl Iterator<Item = (usize, Result<Image>)> + use<I> {
        self.read_stream_unordered_with(requests, StreamOptions::default())
    }

    /// Like [`Self::read_stream_unordered`] with a custom read window. Drop to stop early.
    pub fn read_stream_unordered_with<I: IntoIterator<Item = ReadRequest>>(
        &self,
        requests: I,
        options: StreamOptions,
    ) -> impl Iterator<Item = (usize, Result<Image>)> + use<I> {
        self.0
            .read_stream_unordered_with(Requests(requests.into_iter()), options.into_core())
            .blocking()
    }

    /// Write pixels directly into the caller's sink.
    pub fn read_into(&self, request: ReadRequest, out: &mut dyn Sink) -> Result<()> {
        self.0.read_into(request.0, out)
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
        Engine::global().open_store_blocking(store, path)
    }
}
