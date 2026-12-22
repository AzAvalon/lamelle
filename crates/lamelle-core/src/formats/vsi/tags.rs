//! The Olympus tag tree of a `.vsi` file: each image's true size and
//! pixel size, and the device name.

use std::ops::Range;

use crate::formats::fields::{le_f64, le_i32, le_i64, le_u32};

/// One image's metadata from the `.vsi` tag tree.
#[derive(Default, Clone)]
pub(super) struct VsiImage {
    pub(super) width: u64,
    pub(super) height: u64,
    pub(super) mpp: Option<(f64, f64)>,
}

/// Fields of the Olympus tag tree, flattened in document order.
struct Field {
    tag: i32,
    kind: u32,
    container: bool,
    inline: bool,
    payload: Range<usize>,
}

/// Most fields one tag tree yields: `next` and data offsets may point backwards, and a crafted
/// file walked without a bound revisits its containers exponentially often.
const MAX_FIELDS: usize = 1 << 20;

/// Most volumes one walk of a tag tree visits: an empty one yields no field, and a container
/// revisited walks its empty volumes again.
const MAX_VOLUMES: usize = 1 << 20;

/// The longest device name read, in bytes, and the most fields looked at for one.
const MAX_DEVICE_BYTES: usize = 4096;
const MAX_DEVICE_FIELDS: usize = 64;

/// Walks a volume of the tag tree at `pos`, its fields into `out`; returns where it ended.
/// `volumes` counts down the volumes the walk may still visit.
fn collect(d: &[u8], pos: usize, depth: u32, volumes: &mut usize, out: &mut Vec<Field>) -> usize {
    let n = d.len();
    if depth > 32 || out.len() >= MAX_FIELDS || pos.saturating_add(24) >= n {
        return pos;
    }
    match volumes.checked_sub(1) {
        Some(left) => *volumes = left,
        None => return pos,
    }
    let vs = pos;
    let (Some(dfo), Some(count)) = (le_i64(d, pos + 8), le_u32(d, pos + 16)) else {
        return pos;
    };
    let count = (count & 0x0fff_ffff) as usize;
    // the data offset is relative and signed: a crafted one near i64::MAX must not wrap
    let Some(df) = (vs as i64)
        .checked_add(dfo)
        .and_then(|df| usize::try_from(df).ok())
        .filter(|&df| df < n)
    else {
        return pos + 24;
    };
    let mut pos = df;
    if count > n {
        return pos;
    }
    for _ in 0..count {
        if out.len() >= MAX_FIELDS || *volumes == 0 {
            break;
        }
        // a 16-byte header ending the data is inside it
        let (Some(tw), Some(tag), Some(next), Some(size)) = (
            le_u32(d, pos),
            le_i32(d, pos + 4),
            le_u32(d, pos + 8),
            le_u32(d, pos + 12),
        ) else {
            break;
        };
        let next = next as usize;
        // within the data, or past its end where 32 bits do not hold the sum
        let size_end = |pos: usize| pos.saturating_add(size as usize);
        pos += 16;
        let kind = tw & 0x00ff_ffff;
        let extended = tw & 0x1000_0000 != 0;
        let inline = tw & 0x4000_0000 != 0;
        // an extra tag (dimension index: only fluorescence layouts need it)
        if tw & 0x0800_0000 != 0 {
            if pos + 4 > n {
                break;
            }
            pos += 4;
        }
        if tag < 0 {
            return pos;
        }
        let container = extended && kind <= 2;
        let has_payload = !container && !inline && size > 0;
        if has_payload && size_end(pos) > n {
            break;
        }
        out.push(Field {
            tag,
            kind,
            container,
            inline,
            payload: if has_payload {
                pos..size_end(pos)
            } else {
                pos..pos
            },
        });
        if container {
            if kind == 0 {
                let end = size_end(pos);
                while pos < end && pos < n {
                    let before = pos;
                    pos = collect(d, pos, depth + 1, volumes, out);
                    if pos <= before {
                        break;
                    }
                }
            } else {
                pos = collect(d, pos, depth + 1, volumes, out);
            }
        } else if has_payload {
            pos = size_end(pos);
        }
        if next == 0 {
            return pos;
        }
        match vs.checked_add(next).filter(|&nx| nx < n) {
            Some(nx) => pos = nx,
            None => break,
        }
    }
    pos
}

fn text(d: &[u8], f: &Field) -> String {
    let b = &d[f.payload.clone()];
    let s = if f.kind == 8192 {
        let u: Vec<u16> = b
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        String::from_utf16_lossy(&u)
    } else {
        b.iter().map(|&c| c as char).collect()
    };
    s.replace('\0', "").trim_matches([' ', '\t']).to_string()
}

/// The images of the tag tree (spans opened by 2002 then 2018, closed by 2109 or 2062) and the
/// device name (tag 34).
pub(super) fn parse_tree(d: &[u8]) -> (Vec<VsiImage>, Option<String>) {
    let mut fields = Vec::new();
    if d.len() >= 32 {
        let mut volumes = MAX_VOLUMES;
        collect(d, 8, 0, &mut volumes, &mut fields);
    }
    let device = fields
        .iter()
        .filter(|f| f.tag == 34 && !f.container && !f.payload.is_empty())
        .filter(|f| f.kind == 13 || f.kind == 8192)
        // many fields may share one large payload: a name is short, and among the first
        .filter(|f| f.payload.len() <= MAX_DEVICE_BYTES)
        .take(MAX_DEVICE_FIELDS)
        .map(|f| text(d, f))
        .find(|s| !s.is_empty());
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut open = false;
    let mut prev = 0;
    for (i, f) in fields.iter().enumerate() {
        if f.tag == 2018 && prev == 2002 {
            if open {
                spans.last_mut().unwrap().1 = i;
            }
            spans.push((i, fields.len()));
            open = true;
        } else if open && (f.tag == 2109 || f.tag == 2062) {
            spans.last_mut().unwrap().1 = i;
            open = false;
        }
        prev = f.tag;
    }
    let images = spans
        .iter()
        .map(|&(a, b)| {
            let mut img = VsiImage::default();
            for f in &fields[a..b] {
                if f.container || f.inline || f.payload.is_empty() {
                    continue;
                }
                let p = &d[f.payload.clone()];
                if f.tag == 2053
                    && img.width == 0
                    && let (Some(w), Some(h)) = (le_u32(p, 8), le_u32(p, 12))
                {
                    img.width = u64::from(w);
                    img.height = u64::from(h);
                } else if f.tag == 2019
                    && img.mpp.is_none()
                    && let (Some(x), Some(y)) = (le_f64(p, 0), le_f64(p, 8))
                    && x.is_finite()
                    && y.is_finite()
                    && x > 0.0
                    && y > 0.0
                {
                    img.mpp = Some((x, y));
                }
            }
            img
        })
        .collect();
    (images, device)
}

#[cfg(test)]
mod tests {
    /// A volume whose field points back at itself, a container nesting the same field down to
    /// the depth limit: the walk ends, within its field budget.
    #[test]
    fn cyclic_tag_trees_end() {
        let mut d = vec![0u8; 4096];
        // volume at 8: data fields at 8 + 24, 1000 of them
        d[8 + 8..8 + 16].copy_from_slice(&24i64.to_le_bytes());
        d[8 + 16..8 + 20].copy_from_slice(&1000u32.to_le_bytes());
        // one field: an extended container of kind 1 (a volume), next pointing at itself
        let f = 32;
        d[f..f + 4].copy_from_slice(&(0x1000_0000u32 | 1).to_le_bytes());
        d[f + 4..f + 8].copy_from_slice(&7u32.to_le_bytes());
        d[f + 8..f + 12].copy_from_slice(&24u32.to_le_bytes());
        // the volume it holds (at 48) starts at the same field
        d[48 + 8..48 + 16].copy_from_slice(&(-16i64).to_le_bytes());
        d[48 + 16..48 + 20].copy_from_slice(&1000u32.to_le_bytes());
        let t = std::time::Instant::now();
        let mut out = Vec::new();
        collect(&d, 8, 0, &mut { MAX_VOLUMES }, &mut out);
        assert!(out.len() <= MAX_FIELDS);
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    /// Fields of the device name that all point at one large payload of zeros: the search for a
    /// name ends without converting it for each of them.
    #[test]
    fn device_names_sharing_a_payload_end() {
        let mut d = vec![0u8; 1 << 20];
        d[8 + 8..8 + 16].copy_from_slice(&24i64.to_le_bytes());
        d[8 + 16..8 + 20].copy_from_slice(&100_000u32.to_le_bytes());
        // one field: a text of tag 34 holding the rest of the data, next pointing at itself
        let len = u32::try_from(d.len() - 48).unwrap();
        d[32..36].copy_from_slice(&13u32.to_le_bytes());
        d[36..40].copy_from_slice(&34u32.to_le_bytes());
        d[40..44].copy_from_slice(&24u32.to_le_bytes());
        d[44..48].copy_from_slice(&len.to_le_bytes());
        let t = std::time::Instant::now();
        assert_eq!(parse_tree(&d).1, None);
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        // the same field with a short text is the name
        d[44..48].copy_from_slice(&8u32.to_le_bytes());
        d[48..52].copy_from_slice(b"VS20");
        assert_eq!(parse_tree(&d).1.as_deref(), Some("VS20"));
    }

    /// A container of empty volumes, which yield no field, walked again by each field that
    /// points back at it: the walk ends within its volumes.
    #[test]
    fn revisited_empty_volumes_end() {
        let mut d = vec![0u8; 1 << 20];
        // volume at 8: data fields at 8 + 24, 1000 of them
        d[8 + 8..8 + 16].copy_from_slice(&24i64.to_le_bytes());
        d[8 + 16..8 + 20].copy_from_slice(&1000u32.to_le_bytes());
        // one field: a container of kind 0 holding the rest of the data, next pointing at itself
        d[32..36].copy_from_slice(&0x1000_0000u32.to_le_bytes());
        d[36..40].copy_from_slice(&7u32.to_le_bytes());
        d[40..44].copy_from_slice(&24u32.to_le_bytes());
        d[44..48].copy_from_slice(&u32::MAX.to_le_bytes());
        // volumes of 24 bytes and no field, one after the other
        for v in d[48..].as_chunks_mut::<24>().0 {
            v[8..16].copy_from_slice(&24i64.to_le_bytes());
        }
        let (mut volumes, mut out) = (MAX_VOLUMES, Vec::new());
        collect(&d, 8, 0, &mut volumes, &mut out);
        assert_eq!(volumes, 0);
        // 43 000 volumes a visit: a million in 25 of the 1000
        assert!(out.len() < 30, "{}", out.len());
    }

    /// Data offsets that would overflow (or land before the file, or past its end): the volume
    /// is skipped.
    #[rstest::rstest]
    #[case::max(i64::MAX)]
    #[case::min(i64::MIN)]
    #[case::before_the_file(-9)]
    #[case::at_the_end(56)]
    #[case::past_the_end(1 << 40)]
    fn data_offsets_out_of_range_are_skipped(#[case] dfo: i64) {
        let mut d = vec![0u8; 64];
        d[8 + 8..8 + 16].copy_from_slice(&dfo.to_le_bytes());
        d[8 + 16..8 + 20].copy_from_slice(&1u32.to_le_bytes());
        let mut out = Vec::new();
        assert_eq!(
            collect(&d, 8, 0, &mut { MAX_VOLUMES }, &mut out),
            8 + 24,
            "{dfo}"
        );
        assert!(out.is_empty());
    }

    use rstest::rstest;

    use super::*;

    /// A field of a test tag tree: type word, tag, payload.
    fn field(out: &mut Vec<u8>, kind: u32, tag: i32, payload: &[u8], last: bool) {
        // `next` is relative to the volume start (8); the next field follows this one
        let next = if last {
            0
        } else {
            (out.len() + 16 + payload.len() - 8) as u32
        };
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&next.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
    }

    #[test]
    fn tag_tree_image_size_mpp_and_device() {
        let mut d = b"II*\0\0\0\0\0".to_vec();
        // volume header: data fields right after it, 6 fields
        d.extend_from_slice(&[24, 0, 0, 0, 0, 0, 0, 0]);
        d.extend_from_slice(&24i64.to_le_bytes());
        d.extend_from_slice(&6u32.to_le_bytes());
        d.extend_from_slice(&0u32.to_le_bytes());
        let rect: Vec<u8> = [0i32, 0, 1000, 700]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mpp: Vec<u8> = [0.5f64, 0.25]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let name: Vec<u8> = "VS 1"
            .encode_utf16()
            .flat_map(|c| c.to_le_bytes())
            .collect();
        field(&mut d, 0, 2002, &[], false);
        field(&mut d, 0, 2018, &[], false);
        field(&mut d, 3, 2053, &rect, false);
        field(&mut d, 3, 2053, &[9; 16], false);
        field(&mut d, 4, 2019, &mpp, false);
        field(&mut d, 8192, 34, &name, true);
        d.extend_from_slice(&[0; 32]);
        let (images, device) = parse_tree(&d);
        assert_eq!(images.len(), 1);
        assert_eq!(
            (images[0].width, images[0].height),
            (1000, 700),
            "first boundary wins"
        );
        assert_eq!(images[0].mpp, Some((0.5, 0.25)));
        assert_eq!(device.as_deref(), Some("VS 1"));
    }

    /// A tag tree of one volume holding `fields` (type word, tag, payload), then `pad` bytes.
    fn tree(fields: &[(u32, i32, Vec<u8>)], pad: usize) -> Vec<u8> {
        let mut d = b"II*\0\0\0\0\0".to_vec();
        d.extend_from_slice(&[0; 8]);
        d.extend_from_slice(&24i64.to_le_bytes());
        d.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        d.extend_from_slice(&0u32.to_le_bytes());
        for (i, (kind, tag, payload)) in fields.iter().enumerate() {
            field(&mut d, *kind, *tag, payload, i + 1 == fields.len());
        }
        d.extend_from_slice(&vec![0; pad]);
        d
    }

    fn rect(w: i32, h: i32) -> Vec<u8> {
        [0i32, 0, w, h]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect()
    }

    fn mpp(x: f64, y: f64) -> Vec<u8> {
        [x, y].iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// Width, height and pixel size of an image.
    type Size = (u64, u64, Option<(f64, f64)>);

    fn sizes(d: &[u8]) -> Vec<Size> {
        parse_tree(d)
            .0
            .iter()
            .map(|i| (i.width, i.height, i.mpp))
            .collect()
    }

    /// Images open at 2002 then 2018, close at 2109 or 2062 (or at the next image, or the end).
    #[rstest]
    #[case::two_closed(&[(2002, 0), (2018, 0), (2053, 1), (2109, 0), (2002, 0), (2018, 0), (2053, 2), (2062, 0)], &[1, 2])]
    #[case::open_at_the_end(&[(2002, 0), (2018, 0), (2053, 3)], &[3])]
    #[case::next_image_closes(&[(2002, 0), (2018, 0), (2053, 4), (2002, 0), (2018, 0), (2053, 5)], &[4, 5])]
    #[case::no_2002_first(&[(2001, 0), (2018, 0), (2053, 6)], &[])]
    #[case::size_after_the_close(&[(2002, 0), (2018, 0), (2109, 0), (2053, 7)], &[0])]
    #[case::second_size_ignored(&[(2002, 0), (2018, 0), (2053, 8), (2053, 9)], &[8])]
    #[case::zero_size_then_one(&[(2002, 0), (2018, 0), (2053, 0), (2053, 9)], &[9])]
    fn image_spans(#[case] tags: &[(i32, i32)], #[case] widths: &[u64]) {
        let fields: Vec<_> = tags
            .iter()
            .map(|&(t, w)| match t {
                2053 => (3, t, rect(w, 10)),
                _ => (0, t, Vec::new()),
            })
            .collect();
        let got: Vec<u64> = sizes(&tree(&fields, 32)).iter().map(|s| s.0).collect();
        assert_eq!(got, widths);
    }

    #[rstest]
    #[case::fine(mpp(0.25, 0.5), Some((0.25, 0.5)))]
    #[case::zero(mpp(0.0, 0.5), None)]
    #[case::negative(mpp(0.25, -0.5), None)]
    #[case::nan(mpp(f64::NAN, 0.5), None)]
    // an infinite pixel size is no size
    #[case::infinite(mpp(f64::INFINITY, 0.5), None)]
    #[case::short(mpp(0.25, 0.5)[..15].to_vec(), None)]
    fn pixel_sizes(#[case] p: Vec<u8>, #[case] want: Option<(f64, f64)>) {
        let d = tree(&[(0, 2002, vec![]), (0, 2018, vec![]), (4, 2019, p)], 32);
        assert_eq!(sizes(&d), vec![(0, 0, want)]);
    }

    /// A negative width in the rectangle is read as a u32.
    #[test]
    fn rectangle_sizes_are_unsigned() {
        let d = tree(
            &[(0, 2002, vec![]), (0, 2018, vec![]), (3, 2053, rect(-1, 7))],
            32,
        );
        assert_eq!(sizes(&d), vec![(u64::from(u32::MAX), 7, None)]);
    }

    /// The last field's header ends the file: it is still a field.
    #[test]
    fn a_last_field_ending_the_file_counts() {
        let d = tree(
            &[(0, 2002, vec![]), (3, 2053, rect(5, 6)), (0, 2018, vec![])],
            0,
        );
        let mut out = Vec::new();
        collect(&d, 8, 0, &mut { MAX_VOLUMES }, &mut out);
        assert_eq!(
            out.iter().map(|f| f.tag).collect::<Vec<_>>(),
            [2002, 2053, 2018]
        );
    }

    /// Payloads: a field whose payload runs past the end ends the walk; inline and container
    /// fields have none; the extra-tag flag skips 4 bytes; a negative tag ends the volume.
    #[test]
    fn field_flags() {
        let d = tree(
            &[(0x4000_0000 | 3, 2053, vec![]), (3, 34, b"abc".to_vec())],
            8,
        );
        let mut out = Vec::new();
        collect(&d, 8, 0, &mut { MAX_VOLUMES }, &mut out);
        assert_eq!(out.len(), 2);
        assert!(out[0].inline && out[0].payload.is_empty());
        assert_eq!(&d[out[1].payload.clone()], b"abc");
        // payload past the end
        let mut cut = tree(&[(3, 34, b"abcdef".to_vec())], 0);
        cut.truncate(cut.len() - 1);
        let mut out = Vec::new();
        collect(&cut, 8, 0, &mut { MAX_VOLUMES }, &mut out);
        assert!(out.is_empty());
        // a negative tag: the walk of the volume ends after its header
        let d = tree(&[(3, -1, vec![1, 2]), (3, 34, b"x".to_vec())], 8);
        let mut out = Vec::new();
        assert_eq!(collect(&d, 8, 0, &mut { MAX_VOLUMES }, &mut out), 32 + 16);
        assert!(out.is_empty());
    }

    #[rstest]
    #[case::latin1(13, b"  VS\0 1\t".to_vec(), "VS 1")]
    #[case::latin1_high(13, vec![0xe9, b'a'], "\u{e9}a")]
    #[case::utf16(8192, "Olympus".encode_utf16().flat_map(|c| c.to_le_bytes()).collect(), "Olympus")]
    #[case::utf16_odd_byte(8192, vec![b'A', 0, b'B'], "A")]
    #[case::utf16_lone_surrogate(8192, vec![0x00, 0xd8, b'x', 0], "\u{fffd}x")]
    #[case::only_padding(13, vec![0, b' ', 0, b'\t'], "")]
    fn device_names(#[case] kind: u32, #[case] p: Vec<u8>, #[case] want: &str) {
        let d = tree(&[(kind, 34, p)], 32);
        let (_, device) = parse_tree(&d);
        assert_eq!(device.as_deref(), (!want.is_empty()).then_some(want));
    }

    /// Device names of another kind, or containers, are not names; the first non-empty one wins.
    #[test]
    fn device_name_kinds() {
        let d = tree(
            &[
                (3, 34, b"int".to_vec()),
                (13, 34, b"  ".to_vec()),
                (13, 34, b"second".to_vec()),
                (13, 34, b"third".to_vec()),
            ],
            32,
        );
        assert_eq!(parse_tree(&d).1.as_deref(), Some("second"));
    }

    #[rstest]
    #[case::empty(0)]
    #[case::header_only(8)]
    #[case::thirty_one(31)]
    fn too_short_for_a_tree(#[case] n: usize) {
        let (images, device) = parse_tree(&vec![0xff; n]);
        assert!(images.is_empty() && device.is_none());
    }
}
