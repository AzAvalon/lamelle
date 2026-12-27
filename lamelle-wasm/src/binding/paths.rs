//! Paths of a slide's files: the name of a URL's file, the slide among them, and the URLs of the
//! files of a folder.

use std::fmt::Write as _;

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

/// The folder a slide's one URL names: the URL itself, or, for that of a `zarr.json`, the folder that
/// holds it. The files of an OME-Zarr image are found there by the names its documents give.
pub(crate) struct Folder {
    /// The paths of its files start with this.
    prefix: String,
    /// Its URL, with a slash at its end and without a query.
    url: String,
    /// The query of the URL given, with its `?`: it goes with every request (a signature for the
    /// folder), or empty.
    query: String,
}

impl Folder {
    /// The folder of the slide at `url`, an absolute one, whose path among the files is `name`;
    /// `None` when `url` is not of an HTTP server.
    pub(crate) fn of(url: &str, name: &str) -> Option<Folder> {
        let url = url.split_once('#').map_or(url, |(u, _)| u);
        let (at, query) = url.split_at(url.find('?').unwrap_or(url.len()));
        let (scheme, rest) = at.split_once("://")?;
        if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
            || rest.is_empty()
            || rest.starts_with('/')
        {
            return None;
        }
        let (prefix, at) = match at.strip_suffix("/zarr.json") {
            Some(folder) => (String::new(), folder),
            None => (format!("{name}/"), at.strip_suffix('/').unwrap_or(at)),
        };
        Some(Folder {
            prefix,
            url: format!("{at}/"),
            query: query.to_string(),
        })
    }

    /// The URL of the file at `path`, which may come from the slide: always one below the folder,
    /// each part of `path` a name there whatever its characters are. `None` for a path that is not
    /// of a file of the folder.
    pub(crate) fn url(&self, path: &str) -> Option<String> {
        let path = path.strip_prefix(&self.prefix)?;
        if path.split('/').any(|name| matches!(name, "" | "." | "..")) {
            return None;
        }
        let mut url = self.url.clone();
        for b in path.bytes() {
            if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
                url.push(char::from(b));
            } else {
                let _ = write!(url, "%{b:02X}");
            }
        }
        url.push_str(&self.query);
        Some(url)
    }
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

    /// The URL of the file `path` of the slide at `url`.
    fn in_folder(url: &str, path: &str) -> Option<String> {
        Folder::of(url, &file_name(url))?.url(path)
    }

    #[test]
    fn the_files_of_a_folder_have_urls() {
        for (url, path, want) in [
            (
                "https://h/s.zarr",
                "s.zarr/zarr.json",
                "https://h/s.zarr/zarr.json",
            ),
            (
                "https://h/s.zarr/",
                "slide/0/c/1/2/0",
                "https://h/s.zarr/0/c/1/2/0",
            ),
            (
                "https://h/s.zarr/zarr.json",
                "0/zarr.json",
                "https://h/s.zarr/0/zarr.json",
            ),
            ("https://h/zarr.json", "0/0.1.2", "https://h/0/0.1.2"),
            (
                "http://h:8080",
                "h:8080/0/zarr.json",
                "http://h:8080/0/zarr.json",
            ),
            (
                "https://h/a%20b/s.zarr?Policy=p&Signature=a/b?c#top",
                "s.zarr/0/c/0",
                "https://h/a%20b/s.zarr/0/c/0?Policy=p&Signature=a/b?c",
            ),
            (
                "https://h/s.zarr/zarr.json?sv=1",
                "x y/\u{e9}#?%/zarr.json",
                "https://h/s.zarr/x%20y/%C3%A9%23%3F%25/zarr.json?sv=1",
            ),
        ] {
            assert_eq!(in_folder(url, path).as_deref(), Some(want), "{url} {path}");
        }
        // no file of the folder, and URLs that have none
        for (url, path) in [
            ("https://h/s.zarr", "other/zarr.json"),
            ("https://h/s.zarr", "s.zarr"),
            ("https://h/s.zarr", "s.zarrs/zarr.json"),
            ("blob:https://h/1234", "1234/zarr.json"),
            ("data:text/plain,a", "slide/zarr.json"),
            ("https://", "slide/zarr.json"),
            ("https:///zarr.json", "0/zarr.json"),
        ] {
            assert_eq!(in_folder(url, path), None, "{url} {path}");
        }
    }

    /// Whatever the path, read as a browser reads a URL: the file is below the folder, on its
    /// server, with the query given, and two paths are two files.
    #[test]
    fn no_path_leaves_the_folder() {
        const PARTS: [&str; 24] = [
            "",
            ".",
            "..",
            "...",
            "%2e%2e",
            "%2E.",
            ".%2e",
            "%2f",
            "%5c..",
            "\\",
            "..\\..",
            "\\\\host",
            "http:",
            "host",
            "//",
            "?",
            "#",
            "?a=b",
            "@",
            ":80",
            "\0",
            "\t..\n",
            "\u{e9}\u{2215}",
            "zarr.json",
        ];
        let mut seen = std::collections::HashMap::new();
        for (given, folder) in [
            (
                "https://user@h.example:8443/a%20b/s.zarr/zarr.json?sig=x%2Fy&e=1",
                "/a%20b/s.zarr/",
            ),
            ("https://user@h.example:8443/zarr.json?sig=x%2Fy&e=1", "/"),
        ] {
            let root = url::Url::parse(given).unwrap();
            for n in 0..24usize.pow(3) {
                let parts = [PARTS[n % 24], PARTS[n / 24 % 24], PARTS[n / 576]];
                for path in [parts.concat(), parts.join("/")] {
                    let Some(got) = in_folder(given, &path) else {
                        let named = |p: &str| !matches!(p, "" | "." | "..");
                        assert!(!path.split('/').all(named), "{path:?} is refused");
                        continue;
                    };
                    let url = url::Url::parse(&got).unwrap();
                    assert_eq!(url.as_str(), got, "{path:?}: not read as it is written");
                    assert_eq!(url.origin(), root.origin(), "{path:?}: {got}");
                    assert_eq!(url.username(), root.username(), "{path:?}: {got}");
                    assert_eq!(
                        (url.query(), url.fragment()),
                        (root.query(), None),
                        "{path:?}: {got}"
                    );
                    let below = url.path().strip_prefix(folder);
                    assert!(below.is_some_and(|p| !p.is_empty()), "{path:?}: {got}");
                    let other = seen.insert(got.clone(), path.clone());
                    assert!(
                        other.is_none_or(|o| o == path),
                        "{path:?}: {got} of another path"
                    );
                }
            }
        }
    }
}
