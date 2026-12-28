//! The object_store clients of the URLs, built with the store's settings.

use std::sync::Arc;

use object_store::{ObjectStore, list::PaginatedListStore};

#[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
use super::attempts::Counted;
use crate::{
    core::{
        error::{Error, InvalidRequest, Result},
        io::redact_urls,
    },
    store::{StoreOptions, adapter::noclients::refuse, stats::Meter},
};

/// A client, and how its service lists one level of a bucket a page at a time, when it can.
pub(super) struct Client {
    pub(super) store: Arc<dyn ObjectStore>,
    pub(super) pages: Option<Arc<dyn PaginatedListStore>>,
}

impl Client {
    /// A client whose service lists one level at a time.
    #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", test))]
    pub(super) fn paged<S: ObjectStore + PaginatedListStore>(store: S) -> Client {
        let store = Arc::new(store);
        Client {
            store: store.clone(),
            pages: Some(store),
        }
    }
}

/// A client that is only known to list everything under a prefix.
impl From<Arc<dyn ObjectStore>> for Client {
    fn from(store: Arc<dyn ObjectStore>) -> Client {
        Client { store, pages: None }
    }
}

/// Whether this build has the client of `feature` (one of [`feature_of`]'s answers).
pub(super) fn built(feature: &str) -> bool {
    (feature == "s3" && cfg!(feature = "s3"))
        || (feature == "gcs" && cfg!(feature = "gcs"))
        || (feature == "azure" && cfg!(feature = "azure"))
        || (feature == "http" && cfg!(feature = "http"))
}

/// The retries of the clients built here (`StoreOptions::max_retries`, `retry_timeout`).
#[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
fn retry(opts: &StoreOptions) -> object_store::RetryConfig {
    object_store::RetryConfig {
        backoff: object_store::BackoffConfig::default(),
        max_retries: opts.max_retries,
        retry_timeout: opts.retry_window(),
    }
}

/// The request deadline as a client option, set key by key: the options the environment
/// gave stay.
#[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
fn timeout(opts: &StoreOptions) -> (object_store::ClientConfigKey, String) {
    (
        object_store::ClientConfigKey::Timeout,
        format!("{}ms", opts.request_timeout.as_millis()),
    )
}

/// A client for `key` (`scheme://bucket`), when the scheme's feature is enabled. Its
/// requests time out and are retried as `opts` says, their attempts counted on `meter`.
#[cfg_attr(
    not(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http")),
    allow(unused_variables, unreachable_code)
)]
pub(super) fn build(
    scheme: &str,
    key: &str,
    url: &str,
    opts: &StoreOptions,
    meter: &Arc<Meter>,
) -> Result<Client> {
    let err = |e: object_store::Error| -> Error {
        // the builder's message may quote the URL, or the endpoint of the environment, with
        // its credentials: none of it when they could be cut wrongly (a space in a password)
        let reason = e.to_string();
        let shown = if reason.contains(url) || reason.contains('@') {
            "invalid URL".to_string()
        } else {
            redact_urls(&reason)
        };
        InvalidRequest::location(url, shown).into()
    };
    let client = match scheme {
        #[cfg(feature = "s3")]
        "s3" | "s3a" => {
            use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey};
            let (k, v) = timeout(opts);
            Client::paged(
                AmazonS3Builder::from_env()
                    .with_url(key)
                    .with_config(AmazonS3ConfigKey::Client(k), v)
                    .with_retry(retry(opts))
                    .with_http_connector(Counted::new(Arc::clone(meter)))
                    .build()
                    .map_err(err)?,
            )
        }
        #[cfg(feature = "gcs")]
        "gs" => {
            use object_store::gcp::{GoogleCloudStorageBuilder, GoogleConfigKey};
            let (k, v) = timeout(opts);
            Client::paged(
                GoogleCloudStorageBuilder::from_env()
                    .with_url(key)
                    .with_config(GoogleConfigKey::Client(k), v)
                    .with_retry(retry(opts))
                    .with_http_connector(Counted::new(Arc::clone(meter)))
                    .build()
                    .map_err(err)?,
            )
        }
        #[cfg(feature = "azure")]
        "az" | "abfs" | "abfss" => {
            use object_store::azure::{AzureConfigKey, MicrosoftAzureBuilder};
            let (k, v) = timeout(opts);
            Client::paged(
                MicrosoftAzureBuilder::from_env()
                    .with_url(key)
                    .with_config(AzureConfigKey::Client(k), v)
                    .with_retry(retry(opts))
                    .with_http_connector(Counted::new(Arc::clone(meter)))
                    .build()
                    .map_err(err)?,
            )
        }
        #[cfg(feature = "http")]
        "http" | "https" => {
            let (k, v) = timeout(opts);
            // the URL is the endpoint; a URL that says `http://` asks for plain HTTP,
            // which the client refuses unless allowed
            let store: Arc<dyn ObjectStore> = Arc::new(
                object_store::http::HttpBuilder::new()
                    .with_url(key)
                    .with_config(k, v)
                    .with_config(
                        object_store::ClientConfigKey::AllowHttp,
                        (scheme == "http").to_string(),
                    )
                    .with_retry(retry(opts))
                    .with_http_connector(Counted::new(Arc::clone(meter)))
                    .build()
                    .map_err(err)?,
            );
            Client::from(store)
        }
        _ => return Err(refuse(url)),
    };
    Ok(client)
}
