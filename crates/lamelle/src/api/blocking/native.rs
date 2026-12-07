//! The blocking calls of the engine and the slide.

#[cfg(not(target_arch = "wasm32"))]
mod calls {
    #[cfg(feature = "object-store")]
    use std::sync::Arc;

    use bytes::Bytes;

    #[cfg(feature = "deepzoom")]
    use crate::deepzoom::DeepZoom;

    use crate::{
        api::{Engine, Image, Location, OpenOptions, ReadRequest, Slide},
        core::{
            error::Result,
            exec::{Mode, Sink},
            geom::Region,
            task::block_on,
        },
    };

    /// Whether the `w` x `h` window at (`x`, `y`) meets one of `regions`. An empty window meets
    /// none.
    fn meets(regions: &[Region], x: i64, y: i64, w: u64, h: u64) -> bool {
        if w == 0 || h == 0 {
            return false;
        }
        let x1 = x.saturating_add_unsigned(w);
        let y1 = y.saturating_add_unsigned(h);
        regions.iter().any(|r| {
            r.x < x1
                && x < r.x.saturating_add_unsigned(r.width)
                && r.y < y1
                && y < r.y.saturating_add_unsigned(r.height)
        })
    }

    impl Engine {
        /// Opens the slide at `loc` on the calling thread.
        ///
        /// # Errors
        ///
        /// The slide cannot be found or read, no driver knows it, or it is damaged.
        pub fn open(&self, loc: impl Into<Location>) -> Result<Slide> {
            block_on(self.open_here(loc.into(), OpenOptions::default()))
        }

        /// [`Engine::open`] with options of its own.
        ///
        /// # Errors
        ///
        /// As [`Engine::open`], and limits of the options that are 0.
        pub fn open_with(&self, loc: impl Into<Location>, opts: OpenOptions) -> Result<Slide> {
            block_on(self.open_here(loc.into(), opts))
        }
    }

    impl Slide {
        /// Opens the slide at `loc` with the default engine ([`Engine::global`]).
        ///
        /// # Errors
        ///
        /// As [`Engine::open`].
        pub fn open(loc: impl Into<Location>) -> Result<Slide> {
            Engine::global().open(loc)
        }

        /// Opens the slide at `path` in an object store you built and configured yourself
        /// (credentials, endpoint, middleware, an in-memory or local store), with the default
        /// engine. The other files of a slide of several files are found in the same store.
        /// The client keeps its own settings: the client settings of
        /// [`StoreOptions`](crate::StoreOptions) do not apply to it. Each open is a slide of its
        /// own: two opens of one object share no decoded tiles.
        ///
        /// ```no_run
        /// use std::sync::Arc;
        ///
        /// # fn main() -> lamelle::Result<()> {
        /// let store = Arc::new(object_store::memory::InMemory::new());
        /// let slide = lamelle::Slide::open_store(store, "slides/slide.svs")?;
        /// # let _ = slide;
        /// # Ok(()) }
        /// ```
        ///
        /// # Errors
        ///
        /// As [`Engine::open`], and a `path` that names no object.
        #[cfg(feature = "object-store")]
        pub fn open_store(store: Arc<dyn object_store::ObjectStore>, path: &str) -> Result<Slide> {
            let engine = Engine::global();
            let (dir, name) = engine.remotes().store_dir(store, path)?;
            engine.open(Location::Dir(dir, name))
        }

        /// Reads on the calling thread, which decodes and fetches; pixels outside the level
        /// are the background (`Rgb8`) or transparent (`Rgba8`).
        ///
        /// # Errors
        ///
        /// The request does not fit the slide, or a chunk cannot be read or decoded.
        pub fn read(&self, r: impl Into<ReadRequest>) -> Result<Image> {
            block_on(self.read_in(r.into(), Mode::Caller))
        }

        /// [`Slide::read`] into the caller's memory: `out` says the format, the size (the
        /// request's) and the row stride. Pixels outside the level are the background, or
        /// transparent in the formats with alpha.
        ///
        /// # Errors
        ///
        /// As [`Slide::read`], and an output whose size is not the request's or whose format
        /// the slide cannot give.
        pub fn read_into(&self, r: impl Into<ReadRequest>, out: &mut dyn Sink) -> Result<()> {
            block_on(self.read_into_in(r.into(), out, Mode::Caller))
        }

        /// The rectangles of `level` holding data, in its pixels, clipped to it; the whole
        /// level when the format says nothing. Pixels outside them read as background.
        ///
        /// # Errors
        ///
        /// `level` is not a level of the slide, or its tables cannot be read.
        pub fn data_regions(&self, level: usize) -> Result<Vec<Region>> {
            block_on(self.regions_in(level))
        }

        /// Whether the `w` x `h` window at (`x`, `y`) of `level` (its pixels) meets a data
        /// region: `false` means it reads as background only, a read to skip (blank tiles of
        /// a viewer, patches of a training set). Same cost as [`Slide::data_regions`].
        ///
        /// # Errors
        ///
        /// As [`Slide::data_regions`].
        pub fn has_data(&self, level: usize, x: i64, y: i64, w: u64, h: u64) -> Result<bool> {
            let regions = self.data_regions(level)?;
            Ok(meets(&regions, x, y, w, h))
        }

        /// The pixels of the associated image `name` (a label, a macro), RGB.
        ///
        /// # Errors
        ///
        /// The slide has no image of that name, or it cannot be read or decoded.
        pub fn read_associated(&self, name: &str) -> Result<Image> {
            block_on(self.associated_in(name, Mode::Caller))
        }

        /// The slide's ICC profile, `None` when it has none.
        ///
        /// # Errors
        ///
        /// The profile cannot be read, or is larger than `Limits::tag_bytes`.
        pub fn icc_profile(&self) -> Result<Option<Bytes>> {
            block_on(self.icc_in())
        }

        /// The slide's image fitting in `max_width` x `max_height`, aspect ratio kept, RGB, on
        /// the calling thread (feature `deepzoom`).
        ///
        /// # Errors
        ///
        /// As [`Slide::thumbnail_async`].
        #[cfg(feature = "deepzoom")]
        pub fn thumbnail(&self, max_width: u32, max_height: u32) -> Result<Image> {
            block_on(self.thumbnail_in(max_width, max_height, Mode::Caller))
        }
    }

    #[cfg(feature = "deepzoom")]
    impl DeepZoom {
        /// Tile (`col`, `row`) of Deep Zoom level `level`, read and resized on the calling
        /// thread.
        ///
        /// # Errors
        ///
        /// As [`DeepZoom::tile_async`].
        pub fn tile(&self, level: usize, col: u64, row: u64) -> Result<Image> {
            block_on(self.tile_in(level, col, row, Mode::Caller))
        }

        /// The pyramid's image fitting in `max_width` x `max_height`, made on the calling
        /// thread.
        ///
        /// # Errors
        ///
        /// As [`DeepZoom::thumbnail_async`].
        pub fn thumbnail(&self, max_width: u32, max_height: u32) -> Result<Image> {
            block_on(self.thumbnail_in(max_width, max_height, Mode::Caller))
        }
    }
}
