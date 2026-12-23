//! The path to open a slide with, found among the paths of its files from the extensions of the
//! formats ([`Paths`]).

use crate::core::io::MemDir;

use super::{Paths, drivers};

impl MemDir {
    /// The path to open the slide among the files with, when it can be told: see
    /// [`slide_path`](crate::slide_path).
    #[must_use]
    pub fn slide_path(&self) -> Option<String> {
        slide_path(self.paths())
    }
}

/// The path to open a slide with among the paths of its files, when it can be told: the one
/// `.mrxs`, `.vms`, `.vmu` or `.vsi` (whose pixels are in the other files), else a file of a
/// known single-file extension, else the directory of the DICOM files (`""`: the top), else
/// the only file. For files a user picked, or a list of the objects of a slide.
///
/// ```
/// let paths = ["slide/Data0000.dat", "slide/Slidedat.ini", "slide.mrxs"];
/// assert_eq!(lamelle_core::slide_path(paths).as_deref(), Some("slide.mrxs"));
/// assert_eq!(lamelle_core::slide_path(["s/a.dcm", "s/b.dcm"]).as_deref(), Some("s"));
/// assert_eq!(lamelle_core::slide_path(["a.bin", "b.bin"]), None);
/// ```
pub fn slide_path<'a>(paths: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let (mut index, mut single, mut directory) = (None, None, None);
    let mut last = None;
    let mut files = 0_usize;
    for path in paths {
        files += 1;
        last = Some(path);
        let extension = path.rsplit_once('.').map_or("", |(_, e)| e);
        let has =
            |extensions: &[&str]| extensions.iter().any(|e| e.eq_ignore_ascii_case(extension));
        for driver in drivers() {
            match &driver.info().paths {
                Paths::Index(e) if has(e) => index = index.or(Some(path)),
                Paths::Single(e) if has(e) => single = single.or(Some(path)),
                Paths::Directory(e) if has(e) => {
                    directory = directory.or(Some(path.rsplit_once('/').map_or("", |(d, _)| d)));
                }
                _ => {}
            }
        }
    }
    index
        .or(single)
        .or(directory)
        .or(last.filter(|_| files == 1))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::slide_path;

    #[rstest]
    #[case::second_isyntax(&["v2.i2syntax", "x"], Some("v2.i2syntax"))]
    #[case::upper_case(&["notes.txt", "S.SVS"], Some("S.SVS"))]
    #[case::index_before_single(&["a.tif", "s.vms"], Some("s.vms"))]
    #[case::fluorescence_kfb(&["a.kfbf", "b"], Some("a.kfbf"))]
    #[case::first_of_two(&["a.svs", "b.svs"], Some("a.svs"))]
    #[case::only_file(&["a"], Some("a"))]
    #[case::no_extension(&["a", "b"], None)]
    fn paths_of_a_slide(#[case] files: &[&str], #[case] want: Option<&str>) {
        assert_eq!(slide_path(files.iter().copied()).as_deref(), want);
    }
}
