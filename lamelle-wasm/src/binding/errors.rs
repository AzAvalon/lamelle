//! Errors as JavaScript sees them: an `Error` named `LamelleError` with a `kind`, or an
//! `AbortError`; and URLs without their credentials nor query in every message (a presigned URL
//! carries its signature there).

use lamelle::{Error, ErrorKind, InvalidRequest, redact_urls};
use wasm_bindgen::{JsCast, JsValue};

use super::convert::set;

pub(crate) fn no_slide() -> JsValue {
    error(
        "InvalidArgument",
        "no slide among the files: say which with `path`",
    )
}

/// An `Error` named `LamelleError` with its `kind` (module docs).
pub(crate) fn error(kind: &str, msg: &str) -> JsValue {
    let e = js_sys::Error::new(msg);
    e.set_name("LamelleError");
    set(&e, "kind", &kind.into());
    e.into()
}

pub(crate) fn invalid(msg: &str) -> JsValue {
    error("InvalidArgument", msg)
}

/// The kind of a lamelle error, the decision a caller makes.
pub(crate) fn kind(e: &Error) -> &'static str {
    match e {
        Error::NotFound { .. } | Error::NoAssociatedImage(_) => "NotFound",
        Error::UnknownFormat { .. } => "UnknownFormat",
        Error::Unsupported { .. } | Error::FeatureDisabled(_) => "Unsupported",
        Error::Corrupt(_) => "Corrupt",
        Error::Decode { .. } => "Decode",
        Error::Io(_) | Error::Storage(_) if e.kind() == ErrorKind::Changed => "Changed",
        Error::Io(_) | Error::Storage(_) => "Storage",
        Error::LimitExceeded { .. } => "TooLarge",
        Error::InvalidRequest(
            InvalidRequest::Level { .. }
            | InvalidRequest::Image { .. }
            | InvalidRequest::DeepZoomLevel { .. }
            | InvalidRequest::DeepZoomTile { .. },
        ) => "OutOfRange",
        Error::InvalidRequest(_) => "InvalidArgument",
        Error::Shared(inner) => kind(inner),
        _ => "Other",
    }
}

/// `e` as JavaScript sees it: a cancelled call is an `AbortError`.
pub(crate) fn err(e: Error) -> JsValue {
    if matches!(e, Error::Cancelled) {
        return aborted();
    }
    error(kind(&e), &redact_urls(&e.to_string()))
}

pub(crate) fn aborted() -> JsValue {
    let e = js_sys::Error::new("aborted");
    e.set_name("AbortError");
    e.into()
}

/// The message of a JavaScript error, without the secrets of any URL in it: browsers name the
/// URL of a failed request, and a presigned one carries its signature there.
pub(crate) fn js_message(e: JsValue) -> String {
    let msg = e
        .dyn_ref::<js_sys::Error>()
        .map(|e| String::from(e.message()))
        .or_else(|| e.as_string())
        .unwrap_or_else(|| format!("{e:?}"));
    redact_urls(&msg)
}

#[cfg(test)]
mod tests {
    use lamelle::{StorageClass, StorageError};

    use super::*;

    #[test]
    fn errors_have_a_kind() {
        assert_eq!(kind(&Error::not_found("x")), "NotFound");
        assert_eq!(kind(&Error::FeatureDisabled("s3")), "Unsupported");
        let shared = Error::Shared(std::sync::Arc::new(Error::not_found("x")));
        assert_eq!(kind(&shared), "NotFound");
        let settings = Error::InvalidRequest(InvalidRequest::Settings("x".into()));
        assert_eq!(kind(&settings), "InvalidArgument");
        for (class, want) in [
            (StorageClass::Changed, "Changed"),
            (StorageClass::Timeout, "Storage"),
        ] {
            let storage = Error::Storage(StorageError::of(class, "http://h/s.svs"));
            assert_eq!(kind(&storage), want);
        }
    }
}
