//! The store logic of an engine, made on first use: by the first URL, or the first back-end a
//! binding hands in.

use std::sync::{Arc, Mutex};

use crate::{
    core::{error::Result, io::Dir, limits::Limits, sync::lock, task::Spawn},
    store::{Backend, Store, StoreOptions, StoreStats},
};

pub(crate) struct LazyStore {
    opts: StoreOptions,
    limits: Limits,
    spawner: Arc<dyn Spawn>,
    store: Mutex<Option<Store>>,
}

impl LazyStore {
    pub(crate) fn new(limits: Limits, spawner: Arc<dyn Spawn>, opts: StoreOptions) -> LazyStore {
        LazyStore {
            opts,
            limits,
            spawner,
            store: Mutex::new(None),
        }
    }

    /// The store, made now if it was not.
    pub(crate) fn get(&self) -> Result<Store> {
        let mut store = lock(&self.store);
        if let Some(s) = store.as_ref() {
            return Ok(s.clone());
        }
        let s = Store::new(self.opts.clone(), self.limits, Arc::clone(&self.spawner))?;
        *store = Some(s.clone());
        Ok(s)
    }

    /// Empties the store's caches, when it is made. Its clients and threads stay.
    pub(crate) fn clear(&self) {
        if let Some(store) = lock(&self.store).as_ref() {
            store.clear();
        }
    }

    /// The store's counters, once it is made.
    pub(crate) fn stats(&self) -> Option<StoreStats> {
        lock(&self.store).as_ref().map(Store::stats)
    }

    /// The objects under `prefix` of `backend`, read through this store.
    pub(crate) fn dir(&self, backend: Arc<dyn Backend>, prefix: &str) -> Result<Arc<dyn Dir>> {
        Ok(self.get()?.dir(backend, prefix))
    }
}
