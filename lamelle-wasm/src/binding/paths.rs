//! Paths of a slide's files: the name of a URL's file, and the slide among them.

use lamelle::redact;
pub(crate) use lamelle::slide_path;

/// The last part of `url`'s path, without its query: the file name a driver reads the
/// extension of.
pub(crate) fn file_name(url: &str) -> String {
    let shown = redact(url);
    let path = shown.split('#').next().unwrap_or("");
    path.rsplit('/')
        .next()
        .filter(|n| !n.is_empty() && !n.contains("://"))
        .unwrap_or("slide")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_slide_among_the_files() {
        assert_eq!(
            slide_path(["s/Index.dat", "s.mrxs"]).as_deref(),
            Some("s.mrxs")
        );
        assert_eq!(slide_path(["a/1.dcm", "a/2.dcm"]).as_deref(), Some("a"));
        assert_eq!(slide_path(["v2.i2syntax"]).as_deref(), Some("v2.i2syntax"));
        assert_eq!(slide_path(["a.txt", "b.txt"]), None);
    }

    #[test]
    fn names_of_urls() {
        assert_eq!(file_name("https://h/d/s.svs?X-Amz-Signature=x"), "s.svs");
        assert_eq!(file_name("https://h/"), "slide");
    }
}
