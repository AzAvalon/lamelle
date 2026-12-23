//! The rules of the `fetch` back-end that need no browser: which replies are asked again, how a
//! refusal is classed and redacted, and which entity tags are versions.

use std::{future::Future, sync::Arc};

use futures_util::future::{Either, select};
use lamelle::{Error, StorageClass, StorageError, StoreOptions, Version};

/// The tries of a request for the store's `max_retries` (the page's `maxRetries`, which the
/// engine bounds): one more than the retries.
pub(super) fn tries(retries: usize) -> u32 {
    u32::try_from(retries).unwrap_or(u32::MAX).saturating_add(1)
}

/// The requests one of `workers` workers has in flight at once. `total` is the page's
/// `maxRequests`, divided between them, one each at least (0 is left for the engine to refuse).
/// Without one, they share the engine's default, 8 each at least, so that many workers on one slide
/// still read ahead.
pub(super) fn requests_of_a_worker(total: Option<usize>, workers: usize) -> usize {
    let workers = workers.max(1);
    match total {
        Some(total) => (total / workers).max(total.min(1)),
        None => (StoreOptions::default().max_requests / workers).max(8),
    }
}

/// A failed request at `location`. Its class says whether it is asked again
/// ([`StorageClass::is_retryable`]): `Client` for what another try would answer the same.
pub(super) fn failure(location: &str, class: StorageClass, why: impl Into<String>) -> Error {
    Error::Storage(StorageError::of(class, location).with_source(why.into()))
}

/// A version from an entity tag: none for a weak one, which a server never matches.
pub(super) fn version(etag: Option<&str>, len: u64) -> Option<Version> {
    let etag = etag.filter(|e| !e.is_empty() && !e.starts_with("W/"))?;
    Some(Version::Object {
        etag: Arc::from(etag),
        len,
    })
}

pub(super) fn etag_of(v: Option<&Version>) -> Option<String> {
    match v {
        Some(Version::Object { etag, .. }) => Some(etag.to_string()),
        _ => None,
    }
}

/// Whether a reply is worth asking again.
fn transient(status: u16) -> bool {
    status == 429 || status >= 500
}

/// Whether a try that answered `status` or failed is worth asking again: no answer (an error
/// of a class that is retryable), throttling or a server error.
pub(super) fn worth_again(r: Result<u16, &Error>) -> bool {
    match r {
        Ok(status) => transient(status),
        Err(Error::Storage(e)) => e.retryable,
        Err(_) => false,
    }
}

/// Whether the `attempt`-th try (from 1), which answered `status` or failed, is asked again:
/// [`worth_again`], fewer than `tries`.
pub(super) fn again(r: Result<u16, &Error>, attempt: u32, tries: u32) -> bool {
    worth_again(r) && attempt < tries
}

/// The answer of a hedged request and its twin, `a` and `b` (`status` of an answer): the first
/// final one, a success or a failure not [`worth_again`]. A first answer worth asking again (a
/// 503, throttling, no answer) waits for the other for a `pause` started when that answer
/// arrives (the retry's pause: the other may be the stalled request that was hedged), whose
/// answer is then kept, final or not; past `pause`, the first answer is given back and the
/// request is asked again.
pub(super) async fn first_final<T, F, P>(
    a: F,
    b: F,
    pause: impl FnOnce() -> P,
    status: impl Fn(&T) -> u16,
) -> Result<T, Error>
where
    F: Future<Output = Result<T, Error>> + Unpin,
    P: Future<Output = ()> + Unpin,
{
    let (r, other) = match select(a, b).await {
        Either::Left((r, other)) | Either::Right((r, other)) => (r, other),
    };
    if !worth_again(r.as_ref().map(&status)) {
        return r;
    }
    match select(other, pause()).await {
        Either::Left((o, _)) => o,
        Either::Right(_) => r,
    }
}

/// The pause before the `attempt`-th try (from 1) is asked again, in milliseconds.
pub(super) fn retry_pause_ms(attempt: u32) -> u64 {
    100 << attempt.min(6)
}

/// The failure of a reply that is not a partial content.
pub(super) fn refused(url: &str, status: u16) -> Error {
    match status {
        // redacted: a presigned URL's signature stays out of the error
        404 => Error::not_found(url),
        412 => failure(url, StorageClass::Changed, "HTTP 412"),
        401 | 403 => failure(url, StorageClass::Denied, format!("HTTP {status}")),
        200 => failure(
            url,
            StorageClass::Client,
            "the server does not answer range requests",
        ),
        s if transient(s) => failure(url, StorageClass::Server, format!("HTTP {s}")),
        s => failure(url, StorageClass::Client, format!("HTTP {s}")),
    }
}

/// A server that ignores `If-Match` answers another version: a reply whose tag is not the one
/// asked is `Changed`, never mixed with the version read before. The tags are compared as
/// strings: a weak form (`W/`) of the same tag fails, safely.
pub(super) fn same_version(
    url: &str,
    asked: Option<&str>,
    answered: Option<&str>,
) -> Result<(), Error> {
    match (asked, answered) {
        (Some(want), Some(got)) if want != got => Err(failure(
            url,
            StorageClass::Changed,
            "the file changed on the server",
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tries of a request with three retries.
    const TRIES: u32 = 4;

    /// Asked again: no answer is an error marked retryable; throttling and server errors are
    /// statuses. Four tries in all; other errors and statuses are not asked again.
    #[test]
    fn what_is_asked_again() {
        for s in [429, 500, 502, 503, 504, 599] {
            assert!(again(Ok(s), 1, TRIES), "{s}");
            assert!(again(Ok(s), 3, TRIES), "{s}");
            assert!(!again(Ok(s), 4, TRIES), "{s}");
        }
        for s in [200, 206, 304, 400, 401, 403, 404, 412, 416, 428] {
            assert!(!again(Ok(s), 1, TRIES), "{s}");
        }
        let no_answer = failure("u", StorageClass::Timeout, "no answer");
        assert!(again(Err(&no_answer), 1, TRIES));
        assert!(!again(Err(&no_answer), TRIES, TRIES));
        let refused_once = failure("u", StorageClass::Denied, "HTTP 403");
        assert!(!again(Err(&refused_once), 1, TRIES));
        assert!(!again(Err(&Error::Cancelled), 1, TRIES));
        // the page's `maxRetries`: one try more than retries
        assert!(!again(Ok(503), 1, 1));
        assert!(again(Ok(503), 4, 5));
    }

    /// A future answering `answer` at its `polls`-th poll (a request answered late).
    struct Late {
        polls: u32,
        answer: Option<Result<u16, Error>>,
    }

    impl Future for Late {
        type Output = Result<u16, Error>;
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            self.polls = self.polls.saturating_sub(1);
            if self.polls > 0 {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            std::task::Poll::Ready(self.answer.take().expect("polled after its answer"))
        }
    }

    /// A pause that ends at its `polls`-th poll.
    struct Pause(u32);

    impl Future for Pause {
        type Output = ();
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<()> {
            self.0 = self.0.saturating_sub(1);
            if self.0 > 0 {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            std::task::Poll::Ready(())
        }
    }

    /// The answer of [`first_final`] of a request answered late with `late` (at its third
    /// poll) and its twin answered at once with `now`, the pause ending at its `pause`-th
    /// poll, polled to its end.
    fn race_within(
        late: Result<u16, Error>,
        now: Result<u16, Error>,
        pause: u32,
    ) -> Result<u16, Error> {
        let a = Late {
            polls: 3,
            answer: Some(late),
        };
        let b = Late {
            polls: 1,
            answer: Some(now),
        };
        let mut f = std::pin::pin!(first_final(a, b, || Pause(pause), |s: &u16| *s));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for _ in 0..10 {
            if let std::task::Poll::Ready(r) = f.as_mut().poll(&mut cx) {
                return r;
            }
        }
        panic!("the race never ended");
    }

    /// [`race_within`] with a pause longer than the late answer.
    fn race(late: Result<u16, Error>, now: Result<u16, Error>) -> Result<u16, Error> {
        race_within(late, now, 5)
    }

    /// A hedged request's answer wins over its twin when it is a success or a final failure: a
    /// 503, throttling or no answer waits for the other, within the retry's pause.
    #[test]
    fn only_a_final_answer_wins_a_hedge() {
        // the twin's 503 comes first: the late success wins
        assert_eq!(race(Ok(206), Ok(503)).ok(), Some(206));
        assert_eq!(race(Ok(206), Ok(429)).ok(), Some(206));
        let no_answer = failure("u", StorageClass::Timeout, "no answer");
        assert_eq!(race(Ok(206), Err(no_answer)).ok(), Some(206));
        // a final answer first wins: a success, a refusal
        assert_eq!(race(Ok(503), Ok(206)).ok(), Some(206));
        assert_eq!(race(Ok(206), Ok(404)).ok(), Some(404));
        let refused = failure("u", StorageClass::Denied, "HTTP 403");
        assert!(race(Ok(206), Err(refused)).is_err());
        assert!(race(Ok(206), Err(Error::Cancelled)).is_err());
        // both worth asking again: the later one is kept
        assert_eq!(race(Ok(500), Ok(503)).ok(), Some(500));
        // the other (the stalled request) still unanswered when the pause ends: the 503 is
        // given back, to be asked again, not waited past the pause
        assert_eq!(race_within(Ok(206), Ok(503), 1).ok(), Some(503));
        assert_eq!(race_within(Ok(206), Ok(429), 1).ok(), Some(429));
    }

    /// The pause of a retryable answer starts when it arrives, not when the twin is sent: its
    /// full length is waited for the other, however late the first answer came; a final
    /// answer starts none.
    #[test]
    fn the_retry_pause_starts_at_the_first_answer() {
        let race_at = |a_polls: u32, a: u16, b_polls: u32, b: u16| {
            let started = std::cell::Cell::new(None);
            let polled = std::cell::Cell::new(0);
            let a = Late {
                polls: a_polls,
                answer: Some(Ok(a)),
            };
            let b = Late {
                polls: b_polls,
                answer: Some(Ok(b)),
            };
            let pause = || {
                started.set(Some(polled.get()));
                Pause(3)
            };
            let mut f = std::pin::pin!(first_final(a, b, pause, |s: &u16| *s));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            for k in 0..20 {
                polled.set(k);
                if let std::task::Poll::Ready(r) = f.as_mut().poll(&mut cx) {
                    return (r.ok(), started.get());
                }
            }
            panic!("the race never ended");
        };
        // the twin's 503 at the 5th poll: the pause (3 polls) starts then, so the success at
        // the 7th is still waited for
        assert_eq!(race_at(7, 206, 5, 503), (Some(206), Some(4)));
        // past the pause: the 503 comes back
        assert_eq!(race_at(9, 206, 5, 503), (Some(503), Some(4)));
        // a final first answer: no pause
        assert_eq!(race_at(9, 206, 5, 206), (Some(206), None));
    }

    /// The retry pauses double from 200 ms up to 6.4 s.
    #[test]
    fn retry_pauses_double_up_to_a_cap() {
        assert_eq!(retry_pause_ms(1), 200);
        assert_eq!(retry_pause_ms(2), 400);
        assert_eq!(retry_pause_ms(6), 6400);
        assert_eq!(retry_pause_ms(u32::MAX), 6400);
    }

    #[test]
    fn requests_are_shared_between_the_workers() {
        for (total, workers, each) in [
            (None, 1, 64),
            (None, 4, 16),
            (None, 7, 9),
            (None, 32, 8),
            (None, 0, 64),
            (Some(64), 4, 16),
            (Some(16), 4, 4),
            (Some(10), 4, 2),
            (Some(3), 4, 1),
            (Some(1), 1, 1),
            (Some(0), 4, 0),
        ] {
            assert_eq!(
                requests_of_a_worker(total, workers),
                each,
                "{total:?} by {workers}"
            );
        }
    }

    /// `maxRetries` gives one try more than its retries.
    #[test]
    fn tries_are_one_more_than_retries() {
        assert_eq!(tries(0), 1);
        assert_eq!(tries(3), TRIES);
        assert_eq!(tries(usize::MAX), u32::MAX);
        let t = tries(3);
        assert!(again(Ok(503), t - 1, t));
        assert!(!again(Ok(503), t, t));
    }

    /// A 404 is `NotFound`, its URL without the query (a presigned URL's signature) nor the
    /// credentials; the other refusals are classed, their location redacted too.
    #[test]
    fn refusals_are_classed_and_redacted() {
        let url = "https://user:secret@host/d/slide.tif?X-Amz-Signature=sig";
        let shown = "https://host/d/slide.tif";
        match refused(url, 404) {
            Error::NotFound { path, .. } => assert_eq!(path, shown),
            e => panic!("{e}"),
        }
        let classes = [
            (412, StorageClass::Changed, false),
            (401, StorageClass::Denied, false),
            (403, StorageClass::Denied, false),
            (200, StorageClass::Client, false),
            (400, StorageClass::Client, false),
            (429, StorageClass::Server, true),
            (500, StorageClass::Server, true),
            (503, StorageClass::Server, true),
        ];
        for (status, class, retryable) in classes {
            match refused(url, status) {
                Error::Storage(e) => {
                    assert_eq!((e.class, e.retryable), (class, retryable), "{status}");
                    assert_eq!(e.location, shown, "{status}");
                }
                e => panic!("{status}: {e}"),
            }
        }
        for status in [404, 403, 500] {
            let text = refused(url, status).to_string();
            assert!(!text.contains("sig") && !text.contains("secret"), "{text}");
        }
    }

    /// A strong entity tag is a version, of the file's size; a weak or empty one is none (a
    /// server never matches it), and no version asks for no tag.
    #[test]
    fn versions_from_tags() {
        assert_eq!(
            version(Some("\"abc\""), 12),
            Some(Version::Object {
                etag: Arc::from("\"abc\""),
                len: 12
            })
        );
        assert_eq!(version(Some("W/\"abc\""), 12), None);
        assert_eq!(version(Some(""), 12), None);
        assert_eq!(version(None, 12), None);
        let v = version(Some("\"abc\""), 12);
        assert_eq!(etag_of(v.as_ref()).as_deref(), Some("\"abc\""));
        assert_eq!(etag_of(None), None);
    }

    /// A reply of another tag than the one asked is `Changed`; no tag asked, or none
    /// answered, is not checked.
    #[test]
    fn a_reply_of_another_version_is_changed() {
        assert!(same_version("u", Some("\"a\""), Some("\"a\"")).is_ok());
        assert!(same_version("u", None, Some("\"a\"")).is_ok());
        assert!(same_version("u", Some("\"a\""), None).is_ok());
        for got in ["\"b\"", "W/\"a\""] {
            match same_version("u", Some("\"a\""), Some(got)) {
                Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Changed, "{got}"),
                r => panic!("{got}: {r:?}"),
            }
        }
    }
}
