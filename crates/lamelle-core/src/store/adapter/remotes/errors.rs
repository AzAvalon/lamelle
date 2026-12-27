//! The library's errors for the failed requests of a client: their class, and a message without
//! the secrets a request or a reply may hold.

use std::error::Error as StdError;

use crate::core::{
    error::{Error, StorageClass, StorageError},
    io::redact_urls,
};

/// What precedes the status and the body of a failed reply in object_store's messages, whose
/// type is private.
const STATUS: &str = "Server returned non-2xx status code: ";
/// The same, for a reply of status 200 whose body is an error (S3).
const ERROR_REPLY: &str = "Server returned error response: ";

/// The most characters of a server's own message that an error shows.
const TOLD: usize = 300;
/// The most characters of a client's message that an error shows.
const TEXT: usize = 2_000;

/// The message of a client's error and of its causes, redacted, without the bodies of the
/// server's replies ([`said`]). Never the error itself: its text holds the URL of the
/// request, with its credentials and its query.
fn redacted(e: &dyn StdError) -> String {
    let text = full_text(e);
    let shown = if let Some((before, reply)) = text.split_once(STATUS) {
        let (status, body) = reply.split_once(": ").unwrap_or((reply, ""));
        format!("{before}{STATUS}{status}{}", said(body))
    } else if let Some((before, body)) = text.split_once(ERROR_REPLY) {
        format!("{before}{ERROR_REPLY}{}", said(body))
    } else {
        text
    };
    redact_urls(&shown).chars().take(TEXT).collect()
}

/// The code and the message of a server's error reply, in S3's and Azure's XML or in
/// Google's JSON. Nothing else of the body is shown: S3 answers a wrong signature with the
/// signed request, whose headers hold the session token, and any server may send back what
/// it was asked.
fn said(body: &str) -> String {
    let between = |open: &str, close: &str| {
        let (_, rest) = body.split_once(open)?;
        let (text, _) = rest.split_once(close)?;
        Some(text.trim().chars().take(TOLD).collect::<String>())
    };
    let code = between("<Code>", "</Code>");
    let message = between("<Message>", "</Message>").or_else(|| between("\"message\": \"", "\""));
    [code, message]
        .into_iter()
        .flatten()
        .fold(String::new(), |out, part| format!("{out}: {part}"))
}

/// The message of an error and of its causes.
fn full_text(e: &dyn StdError) -> String {
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        let c_text = c.to_string();
        // most errors already quote their cause
        if !text.contains(&c_text) {
            text.push_str(": ");
            text.push_str(&c_text);
        }
        cause = c.source();
    }
    text
}

/// The class of a request that failed without an answer, when `e` or one of its causes is
/// the HTTP client's error: sent again, it may be answered.
#[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
fn unanswered(e: &(dyn StdError + 'static)) -> Option<StorageClass> {
    use object_store::client::{HttpError, HttpErrorKind};
    let mut cause = Some(e);
    while let Some(c) = cause {
        if let Some(http) = c.downcast_ref::<HttpError>() {
            return match http.kind() {
                HttpErrorKind::Timeout => Some(StorageClass::Timeout),
                HttpErrorKind::Connect | HttpErrorKind::Request | HttpErrorKind::Interrupted => {
                    Some(StorageClass::Server)
                }
                _ => None,
            };
        }
        cause = c.source();
    }
    None
}

/// Without the clients of this library's features there is no HTTP error to look for.
#[cfg(not(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http")))]
fn unanswered(_: &(dyn StdError + 'static)) -> Option<StorageClass> {
    None
}

/// The errors S3 and its token service answer with status 400 when the credentials are at
/// fault: a session token that expired or is not valid.
const BAD_TOKEN: [&str; 5] = [
    "ExpiredToken",
    "InvalidToken",
    "InvalidIdentityToken",
    "RequestExpired",
    "TokenRefreshRequired",
];

/// The class of a failed request by the status of its reply. The status is read in the
/// message: object_store's error does not give it.
fn class_of(e: &object_store::Error) -> StorageClass {
    if let Some(class) = unanswered(e) {
        return class;
    }
    let text = full_text(e);
    if text.contains(ERROR_REPLY) {
        return StorageClass::Server;
    }
    let status = text
        .split_once(STATUS)
        .and_then(|(_, reply)| reply.get(..3)?.parse::<u16>().ok());
    match status {
        Some(400) if BAD_TOKEN.iter().any(|t| text.contains(t)) => StorageClass::Denied,
        Some(401 | 403) => StorageClass::Denied,
        Some(412) => StorageClass::Changed,
        // a method the server does not have: no other try finds it
        Some(501) => StorageClass::Client,
        Some(408 | 429 | 500..=599) => StorageClass::Server,
        Some(400..=499) => StorageClass::Client,
        _ => StorageClass::Other,
    }
}

/// The library's error for a failed request on `location`.
pub(super) fn store_err(location: &str) -> impl Fn(object_store::Error) -> Error + '_ {
    move |e| {
        let class = match &e {
            object_store::Error::NotFound { .. } => return Error::not_found(location),
            object_store::Error::Precondition { .. } => StorageClass::Changed,
            object_store::Error::PermissionDenied { .. }
            | object_store::Error::Unauthenticated { .. } => StorageClass::Denied,
            e => class_of(e),
        };
        Error::Storage(StorageError::of(class, location).with_source(redacted(&e)))
    }
}

/// A reply that is not what was asked.
pub(super) fn wrong(location: &str, what: String) -> Error {
    Error::Storage(StorageError::of(StorageClass::ShortRead, location).with_source(what))
}
