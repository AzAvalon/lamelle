use crate::{Engine, Location, OpenOptions, Result, blocking};

impl Engine {
    /// Open on the calling thread, sharing resources with async slides on this engine.
    pub fn open_blocking(&self, location: impl Into<Location>) -> Result<blocking::Slide> {
        self.0.open(location).map(blocking::Slide)
    }

    /// Open on the calling thread with per-slide options.
    pub fn open_with_blocking(
        &self,
        location: impl Into<Location>,
        options: OpenOptions,
    ) -> Result<blocking::Slide> {
        self.0.open_with(location, options).map(blocking::Slide)
    }
}

#[cfg(feature = "object-store")]
use {crate::Slide, object_store::ObjectStore, std::sync::Arc};

#[cfg(feature = "object-store")]
impl Engine {
    /// Open a slide on this engine using a caller-configured store.
    pub async fn open_store(&self, store: Arc<dyn ObjectStore>, path: &str) -> Result<Slide> {
        self.open(self.0.store_location(store, path)?).await
    }

    /// Open a slide on this engine and store on the calling thread.
    pub fn open_store_blocking(
        &self,
        store: Arc<dyn ObjectStore>,
        path: &str,
    ) -> Result<blocking::Slide> {
        self.open_blocking(self.0.store_location(store, path)?)
    }
}

#[cfg(feature = "object-store")]
impl Slide {
    /// Open an object using an existing store client.
    pub async fn open_store(store: Arc<dyn ObjectStore>, path: &str) -> Result<Self> {
        Engine::global().open_store(store, path).await
    }
}
