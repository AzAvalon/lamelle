use crate::{Engine, OpenOptions, Result, Source, blocking};

impl Engine {
    /// Opens a slide whose methods block the calling thread. It shares the engine's caches and
    /// threads with the async slides.
    ///
    /// # Errors
    ///
    /// The slide does not exist, its format is not one lamelle reads, it is damaged or past a
    /// limit, or its storage failed: see [`Error::kind`](crate::Error::kind).
    pub fn open_blocking(&self, location: impl Source) -> Result<blocking::Slide> {
        self.0.open(location.into_location()).map(blocking::Slide)
    }

    /// [`Engine::open_blocking`] with options for this slide only.
    ///
    /// # Errors
    ///
    /// As [`Engine::open_blocking`], or the options are invalid.
    pub fn open_with_blocking(
        &self,
        location: impl Source,
        options: OpenOptions,
    ) -> Result<blocking::Slide> {
        self.0
            .open_with(location.into_location(), options.0)
            .map(blocking::Slide)
    }
}

#[cfg(feature = "object-store")]
use {crate::Slide, object_store::ObjectStore, std::sync::Arc};

#[cfg(feature = "object-store")]
impl Engine {
    /// Opens the slide at `path` of a store client of yours, with its own credentials, endpoint
    /// or middleware. `path` is the key of the object as it is, not percent-encoded; `/` at
    /// its start is left out.
    ///
    /// # Errors
    ///
    /// As [`Engine::open`], or `path` is not a valid object path.
    pub async fn open_store(&self, store: Arc<dyn ObjectStore>, path: &str) -> Result<Slide> {
        self.0
            .open_async(self.0.store_location(store, path)?)
            .await
            .map(Slide)
    }

    /// [`Engine::open_store`] for a slide whose methods block the calling thread.
    ///
    /// # Errors
    ///
    /// As [`Engine::open_store`].
    pub fn open_store_blocking(
        &self,
        store: Arc<dyn ObjectStore>,
        path: &str,
    ) -> Result<blocking::Slide> {
        self.0
            .open(self.0.store_location(store, path)?)
            .map(blocking::Slide)
    }

    /// [`Engine::open_store`] with options for this slide only: lower limits for a file a user
    /// uploaded, for example.
    ///
    /// # Errors
    ///
    /// As [`Engine::open_store`], or the options are invalid.
    pub async fn open_store_with(
        &self,
        store: Arc<dyn ObjectStore>,
        path: &str,
        options: OpenOptions,
    ) -> Result<Slide> {
        self.0
            .open_with_async(self.0.store_location(store, path)?, options.0)
            .await
            .map(Slide)
    }

    /// [`Engine::open_store_with`] for a slide whose methods block the calling thread.
    ///
    /// # Errors
    ///
    /// As [`Engine::open_store_with`].
    pub fn open_store_with_blocking(
        &self,
        store: Arc<dyn ObjectStore>,
        path: &str,
        options: OpenOptions,
    ) -> Result<blocking::Slide> {
        self.0
            .open_with(self.0.store_location(store, path)?, options.0)
            .map(blocking::Slide)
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
    pub async fn open_store(store: Arc<dyn ObjectStore>, path: &str) -> Result<Self> {
        Engine::start_global()?.open_store(store, path).await
    }
}
