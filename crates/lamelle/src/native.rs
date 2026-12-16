use crate::{Engine, OpenOptions, Result, blocking, engine::source};
use std::path::Path;

impl Engine {
    /// Open on the calling thread, sharing resources with async slides on this engine.
    pub fn open_blocking(&self, location: impl AsRef<Path>) -> Result<blocking::Slide> {
        self.0.open(source(location.as_ref())).map(blocking::Slide)
    }

    /// Open on the calling thread with per-slide options.
    pub fn open_with_blocking(
        &self,
        location: impl AsRef<Path>,
        options: OpenOptions,
    ) -> Result<blocking::Slide> {
        self.0
            .open_with(source(location.as_ref()), options)
            .map(blocking::Slide)
    }
}

#[cfg(feature = "object-store")]
use {crate::Slide, object_store::ObjectStore, std::sync::Arc};

#[cfg(feature = "object-store")]
impl Engine {
    /// Open a slide on this engine using a caller-configured store.
    pub async fn open_store(&self, store: Arc<dyn ObjectStore>, path: &str) -> Result<Slide> {
        self.0
            .open_async(self.0.store_location(store, path)?)
            .await
            .map(Slide)
    }

    /// Open a slide on this engine and store on the calling thread.
    pub fn open_store_blocking(
        &self,
        store: Arc<dyn ObjectStore>,
        path: &str,
    ) -> Result<blocking::Slide> {
        self.0
            .open(self.0.store_location(store, path)?)
            .map(blocking::Slide)
    }
}

#[cfg(feature = "object-store")]
impl Slide {
    /// Open an object using an existing store client.
    pub async fn open_store(store: Arc<dyn ObjectStore>, path: &str) -> Result<Self> {
        Engine::global().open_store(store, path).await
    }
}
