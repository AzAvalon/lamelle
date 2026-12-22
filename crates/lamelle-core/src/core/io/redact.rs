//! Locations and messages as logs and errors show them: without credentials and queries.

use std::borrow::Cow;

/// `text` up to its query: to the first `?`, or to the first `%3F`, a `?` a client encoded (it
/// took the query for a part of the object's name).
fn before_query(text: &str) -> &str {
    let plain = text.find('?');
    let encoded = text
        .as_bytes()
        .windows(3)
        .position(|w| w.eq_ignore_ascii_case(b"%3F"));
    match plain.into_iter().chain(encoded).min() {
        Some(i) => &text[..i],
        None => text,
    }
}

/// `loc` as logs and errors show it: a URL without its credentials (`user:password@`) and
/// without its query (`?X-Amz-Signature=...` of a presigned URL), an `http` or `https` URL
/// without its fragment too, and any location without a query. `scheme://host/path` stays as it
/// is, and so does the container of an Azure URL (`abfss://container@account...`), which is not
/// a credential.
#[must_use]
pub fn redact(loc: &str) -> Cow<'_, str> {
    let Some((scheme, rest)) = loc.split_once("://") else {
        // a file's name may hold `%3F`
        return Cow::Borrowed(loc.split('?').next().unwrap_or(""));
    };
    if before_query(scheme).len() < scheme.len() {
        // the `://` is in the query of a location without a scheme
        return Cow::Borrowed(before_query(scheme));
    }
    let authority = rest.split('/').next().unwrap_or("");
    let before_mark = authority.split('?').next().unwrap_or("");
    // The credentials go before the query is looked for: a password may hold a `?` (written
    // `%3F`, or as it is) or a `#`.
    let (container, host) = match before_mark.rfind('@') {
        Some(at) => {
            let user = &authority[..=at];
            let is_container = matches!(scheme, "abfs" | "abfss") && !user.contains(':');
            (if is_container { user } else { "" }, &rest[at + 1..])
        }
        // the part before the `?` may be the start of a password: nothing of it is shown
        None if authority.contains('@') => ("", ""),
        None => ("", rest),
    };
    let mut shown = before_query(host);
    if scheme.starts_with("http") {
        // in an object's key a `#` is a character like another
        shown = shown.split('#').next().unwrap_or("");
    }
    if scheme.len() + "://".len() + container.len() + shown.len() == loc.len() {
        Cow::Borrowed(loc)
    } else {
        Cow::Owned(format!("{scheme}://{container}{shown}"))
    }
}

/// `msg` with every URL in it (up to the next space or quote) redacted: no credentials
/// (`user:password@`), no query, no fragment. Any other word is cut at its query too: a message
/// may name an object by its key alone. For messages that quote URLs, such as a browser's
/// `fetch` failure naming the URL of a presigned request.
#[must_use]
pub fn redact_urls(msg: &str) -> String {
    let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`');
    let mut out = String::with_capacity(msg.len());
    for piece in msg.split_inclusive(ends) {
        let word = piece.trim_end_matches(ends);
        match word.find("://") {
            Some(i) => {
                // the scheme: the letters, digits and `+-.` before `://`
                let head = &word[..i];
                let scheme = head.len()
                    - head
                        .bytes()
                        .rev()
                        .take_while(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
                        })
                        .count();
                out.push_str(&head[..scheme]);
                // the credentials go before the fragment: a password may hold a `#`
                let url = redact(&word[scheme..]);
                out.push_str(url.split('#').next().unwrap_or(""));
            }
            None => {
                let cut = before_query(word);
                // a question mark alone at the end of a word starts no query
                out.push_str(if &word[cut.len()..] == "?" { word } else { cut });
            }
        }
        out.push_str(&piece[word.len()..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::bucket_url("s3://bucket/a/b.svs", "s3://bucket/a/b.svs")]
    #[case::credentials_and_port(
        "https://user:secret@host:8443/s/x.svs",
        "https://host:8443/s/x.svs"
    )]
    #[case::presigned_query("https://host/x.svs?X-Amz-Signature=abc&e=1", "https://host/x.svs")]
    #[case::credentials_no_path("https://u:p@host?sig=1", "https://host")]
    #[case::at_in_path("https://host/a@b/x.svs", "https://host/a@b/x.svs")]
    #[case::local_absolute("/data/slide.svs", "/data/slide.svs")]
    #[case::local_query("dir/x.svs?sig=1", "dir/x.svs")]
    #[case::empty("", "")]
    #[case::only_query("?sig=1", "")]
    #[case::at_in_password("https://u:p@ss@host/x", "https://host/x")]
    #[case::user_only("https://user@host/x", "https://host/x")]
    #[case::empty_userinfo("https://@host/x", "https://host/x")]
    #[case::hash_in_password("https://u:p#w@host/x", "https://host/x")]
    #[case::second_query_mark("https://host/x?a=1?b=2", "https://host/x")]
    #[case::scheme_only("s3://", "s3://")]
    #[case::encoded_query("https://host/x.svs%3Fsig=1", "https://host/x.svs")]
    #[case::encoded_query_lower_case("https://u:p@host/x.svs%3fsig=1", "https://host/x.svs")]
    #[case::fragment("https://u:p@host/x.svs#secret", "https://host/x.svs")]
    #[case::fragment_no_path("http://host#secret", "http://host")]
    #[case::hash_in_a_key("s3://bucket/a#b.svs", "s3://bucket/a#b.svs")]
    #[case::file_name_with_an_encoded_mark("dir/a%3Fb.svs", "dir/a%3Fb.svs")]
    #[case::credentials_then_query_in_authority("https://u:p@host?x@y", "https://host")]
    #[case::encoded_mark_in_password("https://u:p%3Fw@host/x", "https://host/x")]
    #[case::encoded_mark_in_password_lower_case("https://u:p%3fw@host/x?sig=1", "https://host/x")]
    #[case::mark_in_password("https://u:p?w@host/x", "https://")]
    #[case::url_in_a_local_query("dir/x.svs?from=https://u:p@h/y", "dir/x.svs")]
    #[case::azure_container(
        "abfss://slides@acc.dfs.core.windows.net/a.svs?sig=1",
        "abfss://slides@acc.dfs.core.windows.net/a.svs"
    )]
    #[case::azure_password(
        "abfss://c:key@acc.dfs.core.windows.net/a",
        "abfss://acc.dfs.core.windows.net/a"
    )]
    fn redacted_locations_lose_credentials_and_queries(#[case] loc: &str, #[case] shown: &str) {
        assert_eq!(redact(loc), shown, "{loc}");
    }

    #[rstest]
    #[case::bucket_url("s3://b/k")]
    #[case::local("/data/slide.svs")]
    #[case::azure_container("abfss://slides@acc.dfs.core.windows.net/a.svs")]
    #[case::empty("")]
    fn unchanged_locations_are_borrowed(#[case] loc: &str) {
        assert!(matches!(redact(loc), Cow::Borrowed(_)), "{loc}");
    }

    #[rstest]
    #[case::credentials_and_query(
        "Failed to fetch 'https://u:p@h/x?sig=1' now",
        "Failed to fetch 'https://h/x' now"
    )]
    #[case::presigned(
        "load https://b.s3/a.svs?X-Amz-Signature=abc&x=1: network",
        "load https://b.s3/a.svs network"
    )]
    #[case::fragment("http://h/x#frag y", "http://h/x y")]
    #[case::two_urls("a s3://k:s@b/k?q b http://h/y?z", "a s3://b/k b http://h/y")]
    #[case::no_url("no url here", "no url here")]
    #[case::encoded_query(
        "GET http://h/x.svs%3FX-Amz-Signature=abc in 3ms",
        "GET http://h/x.svs in 3ms"
    )]
    #[case::encoded_query_lower_case("GET http://h/x.svs%3fsig=abc", "GET http://h/x.svs")]
    #[case::key_alone("path a/x.svs?sig=abc: denied", "path a/x.svs denied")]
    #[case::key_alone_encoded("path a/x.svs%3Fsig=abc: denied", "path a/x.svs denied")]
    #[case::query_ending_in_a_mark("path x.svs?sig=abc? denied", "path x.svs denied")]
    #[case::question("really? yes", "really? yes")]
    #[case::hash_in_password("to https://u:p#w@h/x failed", "to https://h/x failed")]
    #[case::encoded_mark_in_password("to https://u:p%3Fw@h/x?q=1 failed", "to https://h/x failed")]
    #[case::mark_in_password("to https://u:p?w@h/x failed", "to https:// failed")]
    #[case::azure_container("GET abfs://c@acc.dfs.net/x", "GET abfs://c@acc.dfs.net/x")]
    #[case::line_breaks("a\nhttp://u:p@h/x?q\n b", "a\nhttp://h/x\n b")]
    #[case::scheme_only("x://", "x://")]
    fn messages_lose_every_url_s_secrets(#[case] msg: &str, #[case] shown: &str) {
        assert_eq!(redact_urls(msg), shown);
    }
}
