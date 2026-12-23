//! The store of an engine without object-store clients: the store logic made on first use, for
//! the back-ends a binding hands in (a browser's `fetch`), and URLs refused with the feature
//! they need. The adapter's `Remotes` builds on it; a build without the adapter (feature
//! `object-store` off, or a browser) uses it as it is.

use std::sync::{Arc, Mutex};

use super::url::{feature_of, split};
use crate::{
    core::{
        error::{Error, InvalidRequest, Result},
        io::Dir,
        limits::Limits,
        sync::lock,
        task::Spawn,
    },
    store::{Backend, Store, StoreOptions, StoreStats, UrlDir},
};

/// The store logic of an engine, without clients.
pub(crate) struct NoClients {
    opts: StoreOptions,
    limits: Limits,
    spawner: Arc<dyn Spawn>,
    /// Made by the first URL, or the first back-end a binding hands in.
    store: Mutex<Option<Store>>,
}

impl NoClients {
    pub(crate) fn new(limits: Limits, spawner: Arc<dyn Spawn>, opts: StoreOptions) -> NoClients {
        NoClients {
            opts,
            limits,
            spawner,
            store: Mutex::new(None),
        }
    }

    /// The store logic, made now if it was not.
    pub(crate) fn store(&self) -> Result<Store> {
        let mut store = lock(&self.store);
        if let Some(s) = store.as_ref() {
            return Ok(s.clone());
        }
        let s = Store::new(self.opts.clone(), self.limits, Arc::clone(&self.spawner))?;
        *store = Some(s.clone());
        Ok(s)
    }

    /// Empties the store's caches, once it is made. Its clients and threads stay.
    pub(crate) fn clear(&self) {
        if let Some(store) = lock(&self.store).as_ref() {
            store.clear();
        }
    }

    /// The store's counters, once it is made.
    pub(crate) fn stats(&self) -> Option<StoreStats> {
        lock(&self.store).as_ref().map(Store::stats)
    }

    /// The objects under `prefix` of a back-end a binding hands in.
    pub(crate) fn backend_dir(
        &self,
        backend: Arc<dyn Backend>,
        prefix: &str,
    ) -> Result<Arc<dyn Dir>> {
        Ok(self.store()?.dir(backend, prefix))
    }

    /// No client reads `url` in this build.
    ///
    /// # Errors
    ///
    /// Always: [`Error::FeatureDisabled`] with the scheme's feature, or an invalid location for a
    /// scheme no feature reads.
    pub(crate) fn dir_of(&self, url: &str) -> Result<UrlDir> {
        Err(refuse(url))
    }
}

/// Why no client reads `url`: the feature its scheme needs, or a scheme no feature reads.
pub(crate) fn refuse(url: &str) -> Error {
    match split(url) {
        Err(e) => e,
        Ok(u) => match feature_of(&u.scheme) {
            Some(f) => Error::FeatureDisabled(f),
            None => InvalidRequest::location(url, "an unsupported URL scheme").into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::NoClients;
    use crate::core::{
        error::{Error, InvalidRequest},
        io::BoxFut,
        limits::Limits,
        task::Spawn,
    };
    use crate::store::StoreOptions;

    struct Never;

    impl Spawn for Never {
        fn spawn(&self, _: BoxFut<'static, ()>) {}
        fn spawn_blocking(&self, _: BoxFut<'static, ()>) {}
    }

    /// A URL names the feature its scheme needs; a scheme no feature reads is refused.
    #[test]
    fn urls_name_their_feature() {
        let r = NoClients::new(Limits::default(), Arc::new(Never), StoreOptions::default());
        for (url, feature) in [
            ("s3://b/x.svs", "s3"),
            ("gs://b/x.svs", "gcs"),
            ("abfss://c@a/x.svs", "azure"),
            ("https://h/x.svs", "http"),
        ] {
            assert!(
                matches!(r.dir_of(url), Err(Error::FeatureDisabled(f)) if f == feature),
                "{url}"
            );
        }
        assert!(matches!(
            r.dir_of("ftp://h/x"),
            Err(Error::InvalidRequest(InvalidRequest::Location { .. }))
        ));
        assert_eq!(r.stats(), None);
    }
}
