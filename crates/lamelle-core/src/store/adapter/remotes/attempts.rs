//! The HTTP attempts of the clients built here, on the store's meter: retries (an attempt
//! after a failure, of a GET carrying its [`Attempts`]), throttling, server errors and attempts
//! without an answer, the credential requests included.

use std::{
    fmt,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use bytes::Bytes;
use futures_util::TryStreamExt;
use object_store::client::{
    ClientOptions, HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse,
    HttpResponseBody, HttpService, ReqwestConnector,
};

use crate::{
    core::error::Error,
    store::{flights::Lands, stats::Meter},
};

/// The most bytes read of the body of a failed reply: object_store keeps it whole, and
/// the errors show its code and message only.
const ERROR_BODY: usize = 64 << 10;
/// The most bytes of a reply that is not an object's: a listing or credentials.
/// object_store reads those whole. A page of a listing holds 1,000 objects; a WebDAV
/// server lists everything in one reply, of about 1 KiB an object.
const OTHER_BODY: usize = 64 << 20;

/// The attempts of one GET so far, in its request's extensions, which object_store
/// copies into every attempt: the second and later are retries. None is sent once its readers are
/// gone.
#[derive(Clone, Default)]
pub(crate) struct Attempts {
    sent: Arc<AtomicU32>,
    lands: Option<Lands>,
}

impl Attempts {
    pub(super) fn of(lands: Option<&Lands>) -> Attempts {
        Attempts {
            sent: Arc::default(),
            lands: lands.cloned(),
        }
    }
}

/// A connector whose clients count their attempts on `meter`.
pub(crate) struct Counted {
    inner: Arc<dyn HttpConnector>,
    meter: Arc<Meter>,
}

impl Counted {
    /// reqwest's clients (object_store's), counted.
    pub(crate) fn new(meter: Arc<Meter>) -> Counted {
        Counted::over(Arc::new(ReqwestConnector::default()), meter)
    }

    /// `inner`'s clients, counted.
    pub(crate) fn over(inner: Arc<dyn HttpConnector>, meter: Arc<Meter>) -> Counted {
        Counted { inner, meter }
    }
}

impl fmt::Debug for Counted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Counted")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl HttpConnector for Counted {
    fn connect(&self, options: &ClientOptions) -> object_store::Result<HttpClient> {
        let inner = self.inner.connect(options)?;
        Ok(HttpClient::new(Service {
            inner,
            meter: Arc::clone(&self.meter),
        }))
    }
}

/// The first bytes of `body`, more than `max` when it goes on past them; the rest is
/// not read.
async fn start_of(body: HttpResponseBody, max: usize) -> Result<Vec<u8>, HttpError> {
    let mut chunks = body.bytes_stream();
    let mut read = Vec::new();
    while read.len() <= max
        && let Some(chunk) = chunks.try_next().await?
    {
        read.extend_from_slice(&chunk);
    }
    Ok(read)
}

/// The reply with a body of a bounded length. The body of a failed one is cut (and is
/// text: object_store loses the status of a reply whose body is not). A whole one longer
/// than its limit is an error. The bytes of an object are left as they are: they are
/// counted where they are read.
async fn bounded(reply: HttpResponse, is_object: bool) -> Result<HttpResponse, HttpError> {
    if reply.status().is_success() && is_object {
        return Ok(reply);
    }
    let (parts, body) = reply.into_parts();
    let body = if parts.status.is_success() {
        let read = start_of(body, OTHER_BODY).await?;
        if read.len() > OTHER_BODY {
            let long = format!("a reply longer than {OTHER_BODY} bytes");
            return Err(HttpError::new(
                HttpErrorKind::Decode,
                std::io::Error::other(long),
            ));
        }
        HttpResponseBody::from(read)
    } else {
        let mut read = start_of(body, ERROR_BODY).await?;
        read.truncate(ERROR_BODY);
        HttpResponseBody::from(Bytes::from(String::from_utf8_lossy(&read).into_owned()))
    };
    Ok(HttpResponse::from_parts(parts, body))
}

/// A client whose attempts are counted.
struct Service {
    inner: HttpClient,
    meter: Arc<Meter>,
}

impl fmt::Debug for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Service")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

/// Written out by hand: object_store's trait is `async_trait`, which this crate does
/// not depend on.
impl HttpService for Service {
    fn call<'life0, 'async_trait>(
        &'life0 self,
        req: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, HttpError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let attempts = req.extensions().get::<Attempts>();
            let is_object = attempts.is_some();
            if let Some(a) = attempts
                && a.sent.fetch_add(1, Ordering::Relaxed) > 0
            {
                if a.lands.as_ref().is_some_and(Lands::given_up) {
                    // of a kind object_store does not try again
                    return Err(HttpError::new(HttpErrorKind::Unknown, Error::Cancelled));
                }
                self.meter.retried();
            }
            let got = self.inner.execute(req).await;
            match &got {
                Ok(r) => self.meter.answered(r.status().as_u16()),
                Err(_) => self.meter.transport_error(),
            }
            match got {
                Ok(reply) => bounded(reply, is_object).await,
                Err(e) => Err(e),
            }
        })
    }
}
