//! `/`-separated paths, the same for local files, object stores and files in memory.

use crate::core::error::{CorruptKind, Result, corrupt};

/// `path`, when it stays inside the directory it is relative to: `/`-separated segments that
/// are not empty, not `.` or `..`, and hold no backslash or NUL. The empty path is the directory
/// itself. Every [`Dir`](super::Dir) refuses other paths, so a name read from a slide cannot
/// reach a file outside it.
pub(crate) fn jail(path: &str) -> Result<&str> {
    let bad = |s: &str| s.is_empty() || s == "." || s == ".." || s.contains(['\\', '\0']);
    if !path.is_empty() && path.split('/').any(bad) {
        return Err(corrupt(
            CorruptKind::PathOutside,
            format!("path {path:?} leaves its directory"),
        ));
    }
    Ok(path)
}

/// `path` relative and `/`-separated: a leading `./` or `/` dropped, `\` read as `/`, for paths a
/// caller gives.
pub fn normalize(path: &str) -> String {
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

/// `path` as an object key under a store's prefix: [`jail`]'s rules, except that `\` is an
/// ordinary character of a key (object stores do not split on it). A `\`-separated part that
/// is `.` or `..` is still refused, so a client that maps keys onto a file system splitting on
/// `\` cannot be led out of its directory either.
pub(crate) fn jail_key(path: &str) -> Result<&str> {
    let bad =
        |s: &str| s.is_empty() || s.contains('\0') || s.split('\\').any(|p| p == "." || p == "..");
    if !path.is_empty() && path.split('/').any(bad) {
        return Err(corrupt(
            CorruptKind::PathOutside,
            format!("path {path:?} leaves its directory"),
        ));
    }
    Ok(path)
}

/// Parent directory of a `/`-separated path ("" at the top of a relative path, "/" at the root:
/// the companions of a file there stay there).
pub(crate) fn parent(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some(("", _)) => "/",
        Some((p, _)) => p,
        None => "",
    }
}

pub(crate) fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{}/{name}", dir.trim_end_matches('/'))
    }
}

/// `name` inside `dir`, for names read from a slide's own files: a plain file name. An absolute
/// name, or one with a `..` component, would leave the slide's directory, and one through a
/// subdirectory could pass through a link (the files are opened without following a link in
/// their last component only).
pub(crate) fn child(dir: &str, name: &str) -> Result<String> {
    if name.is_empty() || name.contains(['/', '\\']) || name == ".." || name == "." {
        return Err(corrupt(
            CorruptKind::PathOutside,
            format!("file name {name:?} outside the slide"),
        ));
    }
    Ok(join(dir, name))
}

/// The path without its last extension.
pub(crate) fn strip_extension(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((stem, ext)) if !ext.contains('/') && !stem.ends_with('/') && !stem.is_empty() => stem,
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::core::error::Error;

    #[rstest]
    #[case::top("")]
    #[case::file("x.dcm")]
    #[case::nested("a/b/c.dcm")]
    #[case::dots_inside("a/x..y/...")]
    #[case::hidden("a/.hidden")]
    #[case::unicode("d/é.dat")]
    fn paths_inside_their_directory_pass(#[case] path: &str) {
        assert_eq!(jail(path).unwrap(), path);
    }

    #[test]
    fn a_path_of_a_caller_is_made_relative() {
        assert_eq!(normalize("./a\\b.tif"), "a/b.tif");
        assert_eq!(normalize("/x/y"), "x/y");
        assert_eq!(normalize("/./x"), "x");
    }

    #[rstest]
    fn paths_leaving_their_directory_are_refused(
        #[values(
            "/etc/passwd",
            "/",
            "..",
            "../x",
            "a/../../x",
            "a/..",
            ".",
            "./x",
            "a/./b",
            "a//b",
            "a/",
            "//x",
            "a\\..\\x",
            "x\0y"
        )]
        bad: &str,
    ) {
        match jail(bad) {
            Err(Error::Corrupt(c)) => {
                assert_eq!(c.what, CorruptKind::PathOutside);
                assert_eq!(c.detail, format!("path {bad:?} leaves its directory"));
            }
            other => panic!("{bad:?}: {other:?}"),
        }
    }

    #[rstest]
    #[case::nested("a/b/c.dcm", "a/b")]
    #[case::top("c.dcm", "")]
    #[case::empty("", "")]
    #[case::trailing_slash("a/b/", "a/b")]
    #[case::relative_dot("./x", ".")]
    // a file at the root of the file system has "/" as parent: its companions
    // stay at the root
    #[case::root_file("/x.vsi", "/")]
    fn parents(#[case] path: &str, #[case] parent_dir: &str) {
        assert_eq!(parent(path), parent_dir, "{path:?}");
    }

    #[rstest]
    #[case::top("", "x", "x")]
    #[case::trailing_slash("a/b/", "x", "a/b/x")]
    #[case::plain("a", "x", "a/x")]
    #[case::many_trailing_slashes("a//", "x", "a/x")]
    #[case::root("/", "x", "/x")]
    #[case::empty_name("a", "", "a/")]
    fn joins(#[case] dir: &str, #[case] name: &str, #[case] joined: &str) {
        assert_eq!(join(dir, name), joined);
    }

    /// The directory of a file at the root, joined with a companion's name, stays at the root.
    #[test]
    fn companions_of_a_root_file_stay_at_the_root() {
        assert_eq!(join(parent("/x.vsi"), "_x_"), "/_x_");
    }

    #[rstest]
    #[case::extension("dir/slide.mrxs", "dir/slide")]
    #[case::dot_in_directory("dir.v2/slide", "dir.v2/slide")]
    #[case::hidden(".hidden", ".hidden")]
    #[case::hidden_in_dir("a/.hidden", "a/.hidden")]
    #[case::no_extension("noext", "noext")]
    #[case::two_extensions("a/b.tar.gz", "a/b.tar")]
    #[case::trailing_dot("a/b.", "a/b")]
    #[case::empty("", "")]
    fn extensions(#[case] path: &str, #[case] stem: &str) {
        assert_eq!(strip_extension(path), stem, "{path:?}");
    }

    #[rstest]
    #[case::plain("a/b", "Data0001.dat", "a/b/Data0001.dat")]
    #[case::dots_inside("a", "x..y", "a/x..y")]
    #[case::three_dots("a", "...", "a/...")]
    #[case::top_dir("", "x.dat", "x.dat")]
    #[case::leading_dots(".", "..x", "./..x")]
    #[case::unicode("d", "é.dat", "d/é.dat")]
    fn children_inside_their_directory(
        #[case] dir: &str,
        #[case] name: &str,
        #[case] joined: &str,
    ) {
        assert_eq!(child(dir, name).unwrap(), joined);
    }

    #[rstest]
    fn children_outside_their_directory_are_refused(
        #[values(
            "",
            "/etc/passwd",
            "../x",
            "sub/../../x",
            "..",
            ".",
            "..\\x",
            "sub/x.jpg",
            "sub\\x.jpg",
            "x/",
            "\\"
        )]
        bad: &str,
    ) {
        match child("a", bad) {
            Err(Error::Corrupt(c)) => assert_eq!(c.what, CorruptKind::PathOutside),
            other => panic!("{bad:?}: {other:?}"),
        }
        let msg = child("a", bad).unwrap_err().to_string();
        assert!(
            msg.contains(&format!("file name {bad:?} outside the slide")),
            "{msg}"
        );
    }

    #[test]
    fn keys_keep_backslashes_but_not_dot_parts() {
        for ok in [
            "",
            "a",
            "we\\ird.svs",
            "b/we\\ird.svs",
            "a\\b\\c",
            "..a/b..",
            "a\\.x",
        ] {
            assert_eq!(jail_key(ok).unwrap(), ok, "{ok:?}");
        }
        for bad in [
            "../x", "a/../x", "/x", "a//b", "a/", "./x", "a\\..\\x", "..\\x", "a\\.", "a\0b",
        ] {
            assert!(jail_key(bad).is_err(), "{bad:?}");
        }
    }
}
