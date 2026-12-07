//! The parts of an object-store URL.

use crate::core::error::{InvalidRequest, Result};

/// A URL split: the scheme (lower case), the bucket or host, and the key in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Url<'a> {
    pub scheme: String,
    pub bucket: &'a str,
    pub key: &'a str,
}

/// `scheme://bucket/key`; schemes are case-insensitive (RFC 3986, 3.1).
pub(super) fn split(url: &str) -> Result<Url<'_>> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(InvalidRequest::location(url, "not a URL").into());
    };
    let (bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
    Ok(Url {
        scheme: scheme.to_ascii_lowercase(),
        bucket,
        key,
    })
}

/// The Cargo feature that reads URLs of `scheme`; `None` for a scheme no feature reads.
pub(super) fn feature_of(scheme: &str) -> Option<&'static str> {
    Some(match scheme {
        "s3" | "s3a" => "s3",
        "gs" => "gcs",
        "az" | "abfs" | "abfss" => "azure",
        "http" | "https" => "http",
        _ => return None,
    })
}

/// The directory of `key` in its bucket and the object's name in it.
pub(super) fn parent_and_name(key: &str) -> (&str, &str) {
    key.rsplit_once('/').unwrap_or(("", key))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::s3("s3://b/a/x.svs", "s3", "b", "a/x.svs")]
    #[case::upper("S3://b/x.svs", "s3", "b", "x.svs")]
    #[case::no_key("https://host", "https", "host", "")]
    fn urls_split(
        #[case] url: &str,
        #[case] scheme: &str,
        #[case] bucket: &str,
        #[case] key: &str,
    ) {
        let u = split(url).unwrap();
        assert_eq!((u.scheme.as_str(), u.bucket, u.key), (scheme, bucket, key));
    }

    #[test]
    fn features_by_scheme() {
        assert_eq!(feature_of("s3a"), Some("s3"));
        assert_eq!(feature_of("abfss"), Some("azure"));
        assert_eq!(feature_of("ftp"), None);
        assert_eq!(parent_and_name("a/b/c.tif"), ("a/b", "c.tif"));
        assert_eq!(parent_and_name("c.tif"), ("", "c.tif"));
    }
}
