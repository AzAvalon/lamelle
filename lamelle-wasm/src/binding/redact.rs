//! Locations and messages as logs and errors show them: without credentials and queries.

use std::borrow::Cow;

/// `loc` as logs and errors show it: a URL without its credentials (`user:password@`) and
/// without its query (`?X-Amz-Signature=...` of a presigned URL), and any location without a
/// query. `scheme://host/path` stays as it is.
pub(crate) fn redact(loc: &str) -> Cow<'_, str> {
    let cut = loc.split('?').next().unwrap_or("");
    let Some((scheme, rest)) = cut.split_once("://") else {
        return if cut.len() == loc.len() {
            Cow::Borrowed(loc)
        } else {
            Cow::Owned(cut.to_string())
        };
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    match authority.rsplit_once('@') {
        Some((_, host)) => Cow::Owned(format!("{scheme}://{host}{path}")),
        None if cut.len() == loc.len() => Cow::Borrowed(loc),
        None => Cow::Owned(cut.to_string()),
    }
}

/// `msg` with every URL in it (up to the next space or quote) redacted: no credentials
/// (`user:password@`), no query, no fragment. For messages that quote URLs, such as a browser's
/// `fetch` failure naming the URL of a presigned request.
pub(crate) fn redact_urls(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(i) = rest.find("://") {
        // the scheme: the letters, digits and `+-.` before `://`
        let head = &rest[..i];
        let scheme = head.len()
            - head
                .bytes()
                .rev()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
                .count();
        out.push_str(&head[..scheme]);
        let tail = &rest[scheme..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`'))
            .unwrap_or(tail.len());
        let url = &tail[..end];
        let url = url.split('#').next().unwrap_or(url);
        out.push_str(&redact(url));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_locations_lose_credentials_and_queries() {
        for (loc, shown) in [
            ("s3://bucket/a/b.svs", "s3://bucket/a/b.svs"),
            (
                "https://user:secret@host:8443/s/x.svs",
                "https://host:8443/s/x.svs",
            ),
            (
                "https://host/x.svs?X-Amz-Signature=abc&e=1",
                "https://host/x.svs",
            ),
            ("https://u:p@host?sig=1", "https://host"),
            ("https://host/a@b/x.svs", "https://host/a@b/x.svs"),
            ("/data/slide.svs", "/data/slide.svs"),
            ("dir/x.svs?sig=1", "dir/x.svs"),
            ("", ""),
            ("?sig=1", ""),
            ("https://u:p@ss@host/x", "https://host/x"),
            ("https://user@host/x", "https://host/x"),
            ("https://@host/x", "https://host/x"),
            ("https://u:p#w@host/x", "https://host/x"),
            ("https://host/x?a=1?b=2", "https://host/x"),
            ("s3://", "s3://"),
            ("https://u:p@host?x@y", "https://host"),
        ] {
            assert_eq!(redact(loc), shown, "{loc}");
        }
    }

    #[test]
    fn unchanged_locations_are_borrowed() {
        for loc in ["s3://b/k", "/data/slide.svs", ""] {
            assert!(matches!(redact(loc), Cow::Borrowed(_)), "{loc}");
        }
    }

    #[test]
    fn messages_lose_every_url_s_secrets() {
        for (msg, shown) in [
            (
                "Failed to fetch 'https://u:p@h/x?sig=1' now",
                "Failed to fetch 'https://h/x' now",
            ),
            (
                "load https://b.s3/a.svs?X-Amz-Signature=abc&x=1: network",
                "load https://b.s3/a.svs network",
            ),
            ("http://h/x#frag y", "http://h/x y"),
            ("a s3://k:s@b/k?q b http://h/y?z", "a s3://b/k b http://h/y"),
            ("no url here", "no url here"),
            ("x://", "x://"),
        ] {
            assert_eq!(redact_urls(msg), shown);
        }
    }
}
