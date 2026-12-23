//! Associated JPEGs whose frame declares a side of 0, for the drivers' tests.

use crate::formats::stored::Stored;
use crate::{
    api::Slide,
    core::error::{CodecName, Error, ErrorKind},
};

/// The frames tried: height 0 (a DNL height, or damaged), width 0, both.
pub(crate) const SIDES: [(u16, u16); 3] = [(24, 0), (0, 16), (0, 0)];

/// `jpeg` with its frame header declaring `w` x `h`.
pub(crate) fn with_frame(jpeg: &[u8], w: u16, h: u16) -> Vec<u8> {
    let sof = crate::codecs::jpeg_header(jpeg).unwrap().unwrap().sof;
    let mut j = jpeg.to_vec();
    // SOF: marker, length (2), precision (1), height (2), width (2)
    j[sof + 5..sof + 7].copy_from_slice(&h.to_be_bytes());
    j[sof + 7..sof + 9].copy_from_slice(&w.to_be_bytes());
    j
}

fn unshared(e: &Error) -> &Error {
    match e {
        Error::Shared(inner) => unshared(inner),
        e => e,
    }
}

/// The associated image `name` of `got` is listed with size 0 under the recorded names,
/// and each read fails with a JPEG decode error, as recorded.
pub(crate) fn check(got: &Slide, gold: &Stored, name: &str, what: &str) {
    let mut names: Vec<String> = got.associated().iter().map(|a| a.name.clone()).collect();
    let mut gold_names = gold.associated_images().to_vec();
    names.sort();
    gold_names.sort();
    assert_eq!(names, gold_names, "{what}");
    let a = got
        .associated()
        .iter()
        .find(|a| a.name == name)
        .unwrap_or_else(|| panic!("{what}: no {name}"));
    let listed = (a.width, a.height);
    for _ in 0..2 {
        let e = got.read_associated(name).map(drop).unwrap_err();
        assert!(
            matches!(
                unshared(&e),
                Error::Decode {
                    codec: CodecName::Jpeg,
                    ..
                }
            ),
            "{what}: {e:?}"
        );
        assert_eq!(e.kind(), ErrorKind::BadInput, "{what}");
    }
    assert_eq!(listed, (0, 0), "{what}: {name} listed");
    let o = gold.read_associated_image(name).map(drop).unwrap_err();
    assert!(o.is("Decode/Jpeg"), "{what}: golden {o:?}");
}
