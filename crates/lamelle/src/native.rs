use super::{Result, Slide};

impl Slide {
    /// Open an object using an existing store client.
    pub async fn open_store(
        store: std::sync::Arc<dyn object_store::ObjectStore>,
        path: &str,
    ) -> Result<Self> {
        lamelle_core::Slide::open_store_async(store, path)
            .await
            .map(Self)
    }
}
