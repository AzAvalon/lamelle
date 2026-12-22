//! Classic little-endian TIFF files built in memory, for the unit tests of the TIFF-based readers.

use super::{Tiff, tag};
use crate::core::{io::MemBlob, limits::Limits, task::block_on};

/// A directory entry's value.
#[derive(Clone)]
pub(crate) enum V {
    Short(Vec<u16>),
    Long(Vec<u32>),
    /// Text, a NUL added.
    Ascii(String),
    Rational(Vec<(u32, u32)>),
    /// LONGs, each an offset into the `extra` bytes of [`build`].
    At(Vec<u32>),
    /// As `At`, `None` an offset of 0.
    AtOr0(Vec<Option<u32>>),
    /// Any type and count, these bytes.
    Raw(u16, u32, Vec<u8>),
}

/// One directory: (tag, value), in any order.
pub(crate) type Dir = Vec<(u16, V)>;

fn encode(v: &V, extra_at: u32) -> (u16, u32, Vec<u8>) {
    let le32 = |v: &[u32]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    match v {
        V::Short(s) => (
            3,
            s.len() as u32,
            s.iter().flat_map(|x| x.to_le_bytes()).collect(),
        ),
        V::Long(l) => (4, l.len() as u32, le32(l)),
        V::Ascii(s) => {
            let mut b = s.as_bytes().to_vec();
            b.push(0);
            (2, b.len() as u32, b)
        }
        V::Rational(r) => (
            5,
            r.len() as u32,
            r.iter()
                .flat_map(|&(n, d)| [n.to_le_bytes(), d.to_le_bytes()].concat())
                .collect(),
        ),
        V::At(o) => {
            let o: Vec<u32> = o.iter().map(|x| x + extra_at).collect();
            (4, o.len() as u32, le32(&o))
        }
        V::AtOr0(o) => {
            let o: Vec<u32> = o.iter().map(|x| x.map_or(0, |x| x + extra_at)).collect();
            (4, o.len() as u32, le32(&o))
        }
        V::Raw(t, c, b) => (*t, *c, b.clone()),
    }
}

/// A classic little-endian TIFF of `dirs` chained in order, values of more than 4 bytes after
/// the directories, then `extra`. Returns the file and where `extra` starts.
pub(crate) fn build(dirs: &[Dir], extra: &[u8]) -> (Vec<u8>, u32) {
    let ifd_len = |d: &Dir| 2 + 12 * d.len() as u32 + 4;
    let data_at: u32 = 8 + dirs.iter().map(ifd_len).sum::<u32>();
    let data_len: u32 = dirs
        .iter()
        .flat_map(|d| d.iter())
        .map(|(_, v)| encode(v, 0).2.len() as u32)
        .filter(|&l| l > 4)
        .sum();
    let extra_at = data_at + data_len;
    let mut out = b"II*\0".to_vec();
    out.extend_from_slice(&(if dirs.is_empty() { 0u32 } else { 8 }).to_le_bytes());
    let mut data = Vec::new();
    let mut at = 8;
    for (k, d) in dirs.iter().enumerate() {
        at += ifd_len(d);
        out.extend_from_slice(&(d.len() as u16).to_le_bytes());
        for (t, v) in d {
            let (typ, count, bytes) = encode(v, extra_at);
            out.extend_from_slice(&t.to_le_bytes());
            out.extend_from_slice(&typ.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            if bytes.len() <= 4 {
                let mut b = bytes.clone();
                b.resize(4, 0);
                out.extend_from_slice(&b);
            } else {
                out.extend_from_slice(&(data_at + data.len() as u32).to_le_bytes());
                data.extend_from_slice(&bytes);
            }
        }
        let next = if k + 1 < dirs.len() { at } else { 0 };
        out.extend_from_slice(&next.to_le_bytes());
    }
    out.extend_from_slice(&data);
    out.extend_from_slice(extra);
    (out, extra_at)
}

/// The file of [`build`], opened.
pub(crate) fn open(dirs: &[Dir], extra: &[u8]) -> (MemBlob, Tiff) {
    let f = MemBlob::new(build(dirs, extra).0);
    let t = block_on(Tiff::open(&f, &Limits::DEFAULT))
        .unwrap()
        .expect("a TIFF");
    (f, t)
}

/// An uncompressed 8-bit RGB tiled level of `w` x `h` pixels in `tw` x `th` tiles, tile `i`
/// declared `counts[i]` bytes at offset `i` of the extra bytes (any non-zero offset).
pub(crate) fn tiled_rgb(w: u32, h: u32, tw: u16, th: u16, counts: Vec<u32>) -> Dir {
    let n = counts.len() as u32;
    vec![
        (tag::IMAGE_WIDTH, V::Long(vec![w])),
        (tag::IMAGE_LENGTH, V::Long(vec![h])),
        (tag::BITS_PER_SAMPLE, V::Short(vec![8, 8, 8])),
        (tag::COMPRESSION, V::Short(vec![1])),
        (tag::PHOTOMETRIC, V::Short(vec![2])),
        (tag::SAMPLES_PER_PIXEL, V::Short(vec![3])),
        (tag::TILE_WIDTH, V::Short(vec![tw])),
        (tag::TILE_LENGTH, V::Short(vec![th])),
        (tag::TILE_OFFSETS, V::At((0..n).collect())),
        (tag::TILE_BYTE_COUNTS, V::Long(counts)),
    ]
}

/// Bytes of a 8 x 8 RGB tile.
pub(crate) const TILE: u32 = 8 * 8 * 3;

/// A slide of one level, 16 x 8 pixels in two 8 x 8 uncompressed tiles: tile 0 all `rgb`, tile
/// 1 absent (offset 0), an ICC profile, and `level` added to it. Then a stripped 2 x 2 RGB image
/// of bytes 1 to 12 with `assoc` added, for the drivers.
pub(crate) fn two_tile_file(
    rgb: [u8; 3],
    level: Vec<lamelle_testkit::tiff::Ent>,
    assoc: Vec<lamelle_testkit::tiff::Ent>,
) -> Vec<u8> {
    use lamelle_testkit::tiff::{W, with};
    let mut w = W::classic();
    let tile = w.blob(&rgb.repeat(64));
    let strip = w.blob(&(1..=12u8).collect::<Vec<_>>());
    let mut l = w.rgb_tags(16, 8);
    for e in [
        w.long(tag::TILE_WIDTH, 8),
        w.long(tag::TILE_LENGTH, 8),
        w.offsets(tag::TILE_OFFSETS, &[tile, 0]),
        w.longs(tag::TILE_BYTE_COUNTS, &[TILE, 0]),
        w.ascii(tag::ICC_PROFILE, ICC),
    ]
    .into_iter()
    .chain(level)
    {
        l = with(l, e);
    }
    let mut a = w.rgb_tags(2, 2);
    for e in [
        w.long(tag::STRIP_OFFSETS, u32::try_from(strip).unwrap()),
        w.long(tag::STRIP_BYTE_COUNTS, 12),
    ]
    .into_iter()
    .chain(assoc)
    {
        a = with(a, e);
    }
    let d = [w.ifd(&l), w.ifd(&a)];
    w.chain(&d);
    w.finish()
}

/// The ICC profile of a [`two_tile_file`], a NUL after it.
pub(crate) const ICC: &str = "icc profile bytes";

/// What every driver reads of a [`two_tile_file`]: tile 0, the absent tile as background, the
/// data regions, the associated image `assoc` (bytes 1 to 12), no other one, the ICC profile.
pub(crate) fn check_two_tile_slide(s: &crate::api::Slide, rgb: [u8; 3], assoc: &str) {
    use crate::core::error::Error;
    let img = s
        .read(crate::ReadRequest::at_level(0, 0, 0, 16, 8))
        .unwrap();
    for (i, px) in img.as_bytes().chunks(3).enumerate() {
        let want = if i % 16 < 8 { rgb } else { [255; 3] };
        assert_eq!(px, want, "pixel {i}");
    }
    let regions = s.data_regions(0).unwrap();
    assert_eq!(regions.len(), 1);
    let r = regions[0];
    assert_eq!((r.x, r.y, r.width, r.height), (0, 0, 8, 8));
    let a = s.read_associated(assoc).unwrap();
    assert_eq!((a.width(), a.height()), (2, 2));
    assert_eq!(a.as_bytes(), (1..=12u8).collect::<Vec<_>>());
    let e = s.read_associated("nothing").unwrap_err();
    assert!(
        matches!(e, Error::NoAssociatedImage(ref n) if n == "nothing"),
        "{e:?}"
    );
    let icc = s.icc_profile().unwrap().unwrap();
    assert_eq!(&icc[..], [ICC.as_bytes(), &[0]].concat());
}
