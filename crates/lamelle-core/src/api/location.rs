//! Where a slide is: a local path, a URL, a store, a directory or a single blob of the caller's.

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::core::io::{Blob, Dir, redact};

/// Where a slide is.
#[non_exhaustive]
#[derive(Clone)]
pub enum Location {
    /// A local file, or a local directory (a DICOM series).
    Path(PathBuf),
    /// `s3://`, `gs://`, `az://`, `abfs(s)://`, `http(s)://`.
    Url(String),
    /// A path in the directory of a store that has a client of the caller's: what
    /// `Engine::store_location` gives.
    Store(Arc<dyn Dir>, String),
    /// A path in the caller's own directory. Its scans are not read ahead: nothing tells what a read
    /// of it costs.
    Dir(Arc<dyn Dir>, String),
    /// One blob of the caller's: a slide of one file; companions are not found. Its scans are not
    /// read ahead either.
    Blob(Arc<dyn Blob>),
}

impl Location {
    /// The location as a log line names it: a URL without its query or credentials.
    pub(crate) fn shown(&self) -> String {
        match self {
            Location::Path(p) => p.display().to_string(),
            Location::Url(u) => redact(u).into_owned(),
            Location::Store(_, p) | Location::Dir(_, p) => redact(p).into_owned(),
            Location::Blob(b) => format!("a blob of {} bytes", b.len()),
        }
    }
}

impl fmt::Debug for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Location::Path(p) => f.debug_tuple("Path").field(p).finish(),
            Location::Url(u) => f.debug_tuple("Url").field(&redact(u)).finish(),
            Location::Store(_, p) => f.debug_tuple("Store").field(p).finish(),
            Location::Dir(_, p) => f.debug_tuple("Dir").field(p).finish(),
            Location::Blob(b) => f.debug_tuple("Blob").field(&b.len()).finish(),
        }
    }
}

impl From<&str> for Location {
    /// `scheme://...` is a URL, anything else a path.
    fn from(s: &str) -> Location {
        if s.split_once("://")
            .is_some_and(|(scheme, _)| !scheme.is_empty() && scheme.chars().all(is_scheme_char))
        {
            Location::Url(s.to_string())
        } else {
            Location::Path(PathBuf::from(s))
        }
    }
}

/// A character of a URL scheme (RFC 3986).
fn is_scheme_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

impl From<String> for Location {
    fn from(s: String) -> Location {
        Location::from(s.as_str())
    }
}

impl From<&String> for Location {
    fn from(s: &String) -> Location {
        Location::from(s.as_str())
    }
}

impl From<&Path> for Location {
    fn from(p: &Path) -> Location {
        Location::Path(p.to_path_buf())
    }
}

impl From<PathBuf> for Location {
    fn from(p: PathBuf) -> Location {
        Location::Path(p)
    }
}

impl From<&PathBuf> for Location {
    fn from(p: &PathBuf) -> Location {
        Location::Path(p.clone())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::Location;

    #[rstest]
    #[case::s3("s3://bucket/a.svs", true)]
    #[case::https("https://host/a.svs", true)]
    #[case::abfss("abfss://c@a.dfs.core.windows.net/x", true)]
    #[case::relative("slides/a.svs", false)]
    #[case::absolute("/data/a.svs", false)]
    #[case::colon_in_name("a://b/../c", true)]
    #[case::no_scheme("://x", false)]
    #[case::odd_scheme("a b://x", false)]
    fn urls_and_paths(#[case] s: &str, #[case] url: bool) {
        let got = Location::from(s);
        assert_eq!(matches!(got, Location::Url(_)), url, "{s}");
        assert_eq!(matches!(got, Location::Path(_)), !url, "{s}");
    }
}
