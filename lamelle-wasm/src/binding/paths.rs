//! Paths of a slide's files: the name of a URL's file, paths as the store keys them, and the
//! slide among them.

use super::redact::redact;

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

/// `path` as the store keys it: `/`-separated, relative.
pub(crate) fn normalize(path: &str) -> String {
    let p = path.replace('\\', "/");
    let mut p = p.as_str();
    loop {
        if let Some(rest) = p.strip_prefix("./") {
            p = rest;
        } else if let Some(rest) = p.strip_prefix('/') {
            p = rest;
        } else {
            return p.to_string();
        }
    }
}

/// The path of the slide among the paths of its files, when it can be told: the one `.mrxs`,
/// `.vms`, `.vmu` or `.vsi` (whose pixels are in the other files), else a file of a known
/// single-file extension, else the directory of DICOM files (`""`: the top), else the only
/// file.
pub(crate) fn slide_path<'a>(paths: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let paths: Vec<&str> = paths.into_iter().collect();
    let ext = |p: &str| {
        p.rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default()
    };
    let with = |exts: &[&str]| {
        paths
            .iter()
            .copied()
            .find(|p| exts.contains(&ext(p).as_str()))
    };
    // the index file of a slide of several files names the others
    if let Some(p) = with(&["mrxs", "vms", "vmu", "vsi"]) {
        return Some(p.into());
    }
    let single = [
        "svs", "tif", "tiff", "ndpi", "scn", "bif", "czi", "isyntax", "i2syntax", "svslide", "avs",
        "kfb", "kfbf",
    ];
    if let Some(p) = with(&single) {
        return Some(p.into());
    }
    if let Some(p) = with(&["dcm"]) {
        return Some(p.rsplit_once('/').map_or("", |(d, _)| d).into());
    }
    match paths.as_slice() {
        [p] => Some((*p).into()),
        _ => None,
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
    fn names_of_urls_and_paths() {
        assert_eq!(file_name("https://h/d/s.svs?X-Amz-Signature=x"), "s.svs");
        assert_eq!(file_name("https://h/"), "slide");
        assert_eq!(normalize("./a\\b.tif"), "a/b.tif");
        assert_eq!(normalize("/x/y"), "x/y");
    }
}
