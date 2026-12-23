//! The requests of a file at a URL: ranged GETs with `If-Match`, the first block with
//! `If-None-Match`, every reply checked, within a timeout. `source.rs` sends them for the
//! store.

use std::{ops::Range, rc::Rc, time::Duration};

use bytes::Bytes;
use futures_util::future::{Either, select, try_join_all};
use js_sys::{Object, Promise, Reflect};
use lamelle::{BoxFut, Error, ObjectMeta, Opened, Spawn, StorageClass, StoreOptions, Version};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::Response;

use super::{
    errors::js_message,
    hedge::Hedge,
    http::{NO_ANSWER, Request, cancel, content_range, global_fn, read_body},
    rules::{
        again, etag_of, failure, first_final, refused, retry_pause_ms, same_version, tries,
        version, worth_again,
    },
};

/// How requests are sent: the deadline of one (a flight always ends) and the tries of one that
/// met no answer, throttling or a server error. The page's `requestTimeoutMs` and `maxRetries`.
/// With `hedge`, a slow request gets a twin (`hedge.rs`).
#[derive(Clone)]
pub(crate) struct Requests {
    pub(crate) timeout: Duration,
    pub(crate) tries: u32,
    pub(crate) hedge: Option<Rc<Hedge>>,
}

impl Requests {
    /// The requests of a store with the settings `store`, whose client is the browser.
    pub(crate) fn of(store: &StoreOptions) -> Requests {
        Requests {
            timeout: store.request_timeout,
            tries: tries(store.max_retries),
            hedge: store.hedge.then(|| Rc::new(Hedge::new())),
        }
    }
}

/// Milliseconds of the worker's clock.
fn now() -> f64 {
    js_sys::Date::now()
}

/// [`get`], hedged with `how.hedge`: still unanswered after its class's delay, a twin is sent
/// (within the budget) and the first final answer wins ([`first_final`]: a 503 waits for the
/// other at most `retry_pause` from its arrival, the pause before the request is asked again);
/// the other is aborted (dropped). Only answers that are not worth asking again are latencies
/// of the file's answers: a fast 503 or 429 would lower the delay of the next hedges.
async fn get_hedged(
    url: &str,
    range: &Range<u64>,
    if_match: Option<&str>,
    if_none_match: Option<&str>,
    how: &Requests,
    retry_pause: Duration,
) -> Result<Reply, Error> {
    let len = range.end - range.start;
    let Some(h) = &how.hedge else {
        return get(url, range, if_match, if_none_match, how.timeout).await;
    };
    h.sent();
    let t0 = now();
    let record = |r: &Result<Reply, Error>| {
        if r.as_ref().is_ok_and(|reply| !worth_again(Ok(reply.status))) {
            h.record(len, now() - t0);
        }
    };
    let first = Box::pin(get(url, range, if_match, if_none_match, how.timeout));
    let Some(wait) = h.delay(len) else {
        let r = first.await;
        record(&r);
        return r;
    };
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a delay of milliseconds, at least 10"
    )]
    let pause = Box::pin(futures_timer::Delay::new(Duration::from_millis(
        wait as u64,
    )));
    let first = match select(first, pause).await {
        Either::Left((r, _)) => {
            record(&r);
            return r;
        }
        Either::Right((_, first)) => first,
    };
    if !h.take() {
        let r = first.await;
        record(&r);
        return r;
    }
    h.sent();
    let twin = Box::pin(get(url, range, if_match, if_none_match, how.timeout));
    let retry = || futures_timer::Delay::new(retry_pause);
    let r = first_final(first, twin, retry, |reply: &Reply| reply.status).await;
    record(&r);
    r
}

/// Runs the futures nobody awaits on the page's event loop.
pub(super) struct EventLoop;

impl Spawn for EventLoop {
    fn spawn(&self, fut: BoxFut<'static, ()>) {
        wasm_bindgen_futures::spawn_local(fut);
    }

    fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
        wasm_bindgen_futures::spawn_local(fut);
    }
}

/// What one GET answered.
struct Reply {
    status: u16,
    bytes: Bytes,
    etag: Option<String>,
    /// The range the server says it sent, and the file's size when it said.
    range: Option<(Range<u64>, Option<u64>)>,
}

/// One ranged GET of `url` (`Range`, and `If-Match` or `If-None-Match` when given), its body at
/// most the range's length.
async fn get(
    url: &str,
    range: &Range<u64>,
    if_match: Option<&str>,
    if_none_match: Option<&str>,
    timeout: Duration,
) -> Result<Reply, Error> {
    // what this page or this URL cannot do: another try would fail the same
    let fail = |why: String| failure(url, StorageClass::Client, why);
    let mut req = Request::new().map_err(|f| fail(f.message))?;
    let init = Object::new();
    let headers = Object::new();
    // plain objects: setting a property cannot fail
    let _ = Reflect::set(
        &headers,
        &"Range".into(),
        &format!("bytes={}-{}", range.start, range.end - 1).into(),
    );
    if let Some(e) = if_match {
        let _ = Reflect::set(&headers, &"If-Match".into(), &e.into());
    }
    if let Some(e) = if_none_match {
        let _ = Reflect::set(&headers, &"If-None-Match".into(), &e.into());
    }
    let _ = Reflect::set(&init, &"headers".into(), &headers);
    let _ = Reflect::set(&init, &"signal".into(), &req.controller.signal());
    // the store keeps the bytes itself; the HTTP cache may answer a range with a 200 of its own
    let _ = Reflect::set(&init, &"cache".into(), &"no-store".into());
    let (g, fetch) = global_fn("fetch").map_err(fail)?;
    let p: Promise = fetch
        .call2(&g, &url.into(), &init)
        .map_err(|e| fail(js_message(e)))?
        .unchecked_into();
    let want = range.end - range.start;
    let answer = Box::pin(async {
        let resp: Response = JsFuture::from(p)
            .await
            .map_err(|_| failure(url, StorageClass::Server, NO_ANSWER))?
            .dyn_into()
            .map_err(|_| fail("not a response".into()))?;
        let status = resp.status();
        let header = |n: &str| resp.headers().get(n).ok().flatten();
        let etag = header("ETag");
        let answered = header("Content-Range").as_deref().and_then(content_range);
        if status != 206 {
            cancel(&resp);
            return Ok::<Reply, Error>(Reply {
                status,
                bytes: Bytes::new(),
                etag,
                range: answered,
            });
        }
        // a range past the end of a shorter file is answered up to its end: as long as the
        // server says, within what was asked (the callers check the range answered)
        let want = match &answered {
            Some((a, _)) if a.start == range.start && a.start < a.end && a.end <= range.end => {
                a.end - a.start
            }
            _ => want,
        };
        let bytes = read_body(&resp, want).await.map_err(|f| {
            let class = if f.transient {
                StorageClass::Server
            } else {
                StorageClass::Client
            };
            failure(url, class, f.message)
        })?;
        Ok(Reply {
            status,
            bytes: Bytes::from(bytes),
            etag,
            range: answered,
        })
    });
    let timeout = Box::pin(futures_timer::Delay::new(timeout));
    let reply = match select(answer, timeout).await {
        Either::Left((r, _)) => r?,
        Either::Right(_) => {
            return Err(failure(
                url,
                StorageClass::Timeout,
                "no answer within the request timeout",
            ));
        }
    };
    req.done = true;
    Ok(reply)
}

/// [`get`], asked again after a pause when it met no answer, throttling or a server error.
async fn get_retried(
    url: &str,
    range: &Range<u64>,
    if_match: Option<&str>,
    if_none_match: Option<&str>,
    how: &Requests,
) -> Result<Reply, Error> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let pause = Duration::from_millis(retry_pause_ms(attempt));
        let r = get_hedged(url, range, if_match, if_none_match, how, pause).await;
        if !again(r.as_ref().map(|reply| reply.status), attempt, how.tries) {
            return r;
        }
        futures_timer::Delay::new(pause).await;
    }
}

/// The first `first` bytes of `url` (all of a shorter file), its size and its version.
pub(super) async fn first(
    url: &str,
    first: u64,
    unless: Option<&Version>,
    how: &Requests,
) -> Result<Opened, Error> {
    let unless = etag_of(unless);
    let r = get_retried(url, &(0..first.max(1)), None, unless.as_deref(), how).await?;
    if r.status == 304 {
        return Ok(Opened::Unchanged);
    }
    if r.status != 206 {
        return Err(refused(url, r.status));
    }
    let Some((answered, Some(len))) = r.range else {
        return Err(failure(
            url,
            StorageClass::Client,
            "no Content-Range with the file's size",
        ));
    };
    // from byte 0, as long as asked or as the file
    if answered.start != 0 || answered.end != first.max(1).min(len) {
        return Err(failure(
            url,
            StorageClass::ShortRead,
            format!("bytes {answered:?} of {len} for the first {first}"),
        ));
    }
    let mut bytes = r.bytes;
    if bytes.len() as u64 != answered.end {
        return Err(failure(
            url,
            StorageClass::ShortRead,
            format!("{} bytes for {answered:?}", bytes.len()),
        ));
    }
    bytes.truncate(usize::try_from(first.min(len)).unwrap_or(usize::MAX));
    Ok(Opened::Fresh {
        meta: ObjectMeta {
            len,
            version: version(r.etag.as_deref(), len),
        },
        first: bytes,
    })
}

/// The size and version of `url`, from its first byte: a URL presigned for GET refuses HEAD.
pub(super) async fn head(url: &str, how: &Requests) -> Result<ObjectMeta, Error> {
    match first(url, 1, None, how).await? {
        Opened::Fresh { meta, .. } => Ok(meta),
        Opened::Unchanged => Err(failure(
            url,
            StorageClass::Other,
            "an unconditional request answered as unchanged",
        )),
    }
}

/// The bytes of each of `ranges` of `url`, in the order asked; with `version`, every GET
/// requires it (`If-Match`).
pub(super) async fn ranges(
    url: &str,
    version: Option<&Version>,
    ranges: &[Range<u64>],
    how: &Requests,
) -> Result<Vec<Bytes>, Error> {
    let if_match = etag_of(version);
    try_join_all(ranges.iter().map(|r| {
        let if_match = if_match.clone();
        async move {
            let got = get_retried(url, r, if_match.as_deref(), None, how).await?;
            if got.status != 206 {
                return Err(refused(url, got.status));
            }
            same_version(url, if_match.as_deref(), got.etag.as_deref())?;
            // the range asked, that long: another one is never cached nor sliced
            if got.range.as_ref().map(|(a, _)| a) != Some(r)
                || got.bytes.len() as u64 != r.end - r.start
            {
                return Err(failure(
                    url,
                    StorageClass::ShortRead,
                    format!("{:?}, {} bytes, for {r:?}", got.range, got.bytes.len()),
                ));
            }
            Ok(got.bytes)
        }
    }))
    .await
}
