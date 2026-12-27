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
/// the only file. The `zarr.json` nearest to the top comes before all of them, unless one of them
/// is nearer, or DICOM files are beside it: an image inside an OME-Zarr directory is a part of it, and an OME-Zarr directory
/// beside or below a slide is not the slide. For files a user picked, or a list of the objects of
/// a slide.
///
/// ```
/// let paths = ["slide/Data0000.dat", "slide/Slidedat.ini", "slide.mrxs"];
/// assert_eq!(lamelle_core::slide_path(paths).as_deref(), Some("slide.mrxs"));
/// assert_eq!(lamelle_core::slide_path(["s/a.dcm", "s/b.dcm"]).as_deref(), Some("s"));
/// assert_eq!(lamelle_core::slide_path(["a.bin", "b.bin"]), None);
/// ```
pub fn slide_path<'a>(paths: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let (mut index, mut single, mut directory) = (None, None, None);
    let mut named: Option<(usize, &str)> = None;
    // how deep a `zarr.json` is a part of another slide, or beside one
    let mut too_deep = usize::MAX;
    let mut last = None;
    let mut files = 0_usize;
    for path in paths {
        files += 1;
        last = Some(path);
        let extension = path.rsplit_once('.').map_or("", |(_, e)| e);
        let has =
            |extensions: &[&str]| extensions.iter().any(|e| e.eq_ignore_ascii_case(extension));
        let depth = path.matches('/').count();
        for driver in drivers() {
            match &driver.info().paths {
                Paths::Index(e) if has(e) => {
                    index = index.or(Some(path));
                    too_deep = too_deep.min(depth + 1);
                }
                Paths::Single(e) if has(e) => {
                    single = single.or(Some(path));
                    too_deep = too_deep.min(depth + 1);
                }
                Paths::Directory(e) if has(e) => {
                    directory = directory.or(Some(path.rsplit_once('/').map_or("", |(d, _)| d)));
                    // a directory of DICOM files is a series, whatever else is in it
                    too_deep = too_deep.min(depth);
                }
                Paths::Named(name)
                    if path.rsplit('/').next() == Some(name)
                        && named.is_none_or(|(least, _)| depth < least) =>
                {
                    named = Some((depth, path));
                }
                _ => {}
            }
        }
    }
    named
        .filter(|(depth, _)| *depth < too_deep)
        .map(|(_, path)| path)
        .or(index)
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
    #[case::zarr(
        &["s.zarr/0/zarr.json", "s.zarr/zarr.json", "s.zarr/0/c/0/0/0", "s.zarr/1/zarr.json"],
        Some("s.zarr/zarr.json"),
    )]
    #[case::masks_beside_a_slide(
        &["masks.zarr/zarr.json", "masks.zarr/0/zarr.json", "slide.svs"], Some("slide.svs"),
    )]
    #[case::masks_beside_an_index(
        &["s/Slidedat.ini", "masks.zarr/zarr.json", "s.mrxs"], Some("s.mrxs"),
    )]
    #[case::masks_among_dicom(
        &["s/masks.zarr/zarr.json", "s/a.dcm", "s/b.dcm"], Some("s"),
    )]
    #[case::beside_dicom(&["s/zarr.json", "s/a.dcm", "s/b.dcm"], Some("s"))]
    #[case::beside_dicom_at_the_top(&["zarr.json", "a.dcm"], Some(""))]
    #[case::a_label_in_an_image(
        &["s.zarr/labels/preview.tif", "s.zarr/zarr.json"], Some("s.zarr/zarr.json"),
    )]
    #[case::side_by_side(
        &["preview.tif", "zarr.json", "0/zarr.json"], Some("zarr.json"),
    )]
    fn paths_of_a_slide(#[case] files: &[&str], #[case] want: Option<&str>) {
        assert_eq!(slide_path(files.iter().copied()).as_deref(), want);
    }
}
