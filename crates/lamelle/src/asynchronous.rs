include!("handles.rs");

use crate::{ReadStream, UnorderedReadStream};

impl Slide {
    /// Open with the default engine.
    pub async fn open(location: impl AsRef<Path>) -> Result<Self> {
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

    /// Collect a finite input in order, returning the first error in input order.
    pub async fn read_batch(
        &self,
        requests: impl IntoIterator<Item = ReadRequest>,
    ) -> Result<Vec<Image>> {
        self.read_batch_with(requests, StreamOptions::default())
            .await
    }

    /// Like [`Self::read_batch`] with a custom read window. The vector retains all outputs.
    pub async fn read_batch_with(
        &self,
        requests: impl IntoIterator<Item = ReadRequest>,
        options: StreamOptions,
    ) -> Result<Vec<Image>> {
        self.0
            .read_batch_with(Requests(requests.into_iter()), options.into_core())
            .await
    }

    /// Lazily yield one result per input, in order, including duplicates and errors.
    pub fn read_stream<I: IntoIterator<Item = ReadRequest>>(
        &self,
        requests: I,
    ) -> ReadStream<I::IntoIter> {
        self.read_stream_with(requests, StreamOptions::default())
    }

    /// Like [`Self::read_stream`] with a custom read window.
    pub fn read_stream_with<I: IntoIterator<Item = ReadRequest>>(
        &self,
        requests: I,
        options: StreamOptions,
    ) -> ReadStream<I::IntoIter> {
        ReadStream(
            self.0
                .read_stream_with(Requests(requests.into_iter()), options.into_core()),
        )
    }

    /// Lazily yield indexed results. Ready items may pass slower predecessors.
    pub fn read_stream_unordered<I: IntoIterator<Item = ReadRequest>>(
        &self,
        requests: I,
    ) -> UnorderedReadStream<I::IntoIter> {
        self.read_stream_unordered_with(requests, StreamOptions::default())
    }

    /// Like [`Self::read_stream_unordered`] with a custom read window.
    pub fn read_stream_unordered_with<I: IntoIterator<Item = ReadRequest>>(
        &self,
        requests: I,
        options: StreamOptions,
    ) -> UnorderedReadStream<I::IntoIter> {
        UnorderedReadStream(
            self.0
                .read_stream_unordered_with(Requests(requests.into_iter()), options.into_core()),
        )
    }

    /// Write pixels directly into the caller's sink.
    pub async fn read_into(&self, request: ReadRequest, out: &mut (dyn Sink + Send)) -> Result<()> {
        self.0.read_into_async(request.0, out).await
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
