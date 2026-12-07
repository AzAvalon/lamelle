//! The pure-Rust JPEG 2000 back-end, dicom-toolkit-jpeg2000, behind a bound on the tag trees
//! it builds.

use dicom_toolkit_jpeg2000::{DecodeSettings, Image};

use crate::core::error::{CodecName, Result, decode_err};

use super::{
    super::{
        check::check_frame,
        env::{Env, Tile},
    },
    codestream::MAX_COMPONENTS,
    layout,
};

/// Tag tree nodes the decoder may build for any codestream: the JPEG 2000 slides of
/// tests/data need 2 720 at most (528 for the 512 x 512 tiles of 64 x 64 code-blocks of
/// Aperio 33003), a 1 x 11877 image of 64 x 4 code-blocks 44.7 million (1.4 s). 4
/// million take about 0.1 s (30 ns a node).
const TAG_TREE_NODES: u64 = 1 << 22;

/// And per sample past that: a large image of small code-blocks builds about one node a
/// sample; the decoder spends far more on each sample anyway.
const TAG_TREE_NODES_PER_SAMPLE: u64 = 4;

/// The decoder builds a full quadtree for each tag tree, `max(gx, gy)²` nodes for a grid
/// of `gx` x `gy` code-blocks ([`layout`]): refused past [`TAG_TREE_NODES`], or
/// [`TAG_TREE_NODES_PER_SAMPLE`] a sample, before decoding. OpenJPEG builds `gx * gy`.
fn check_tag_trees(data: &[u8]) -> Result<()> {
    let layout = layout::read(data)
        .ok_or_else(|| decode_err(CodecName::J2k, "JPEG 2000: unreadable headers"))?;
    let (nodes, samples) = layout.tag_tree_nodes();
    let budget = samples
        .saturating_mul(TAG_TREE_NODES_PER_SAMPLE)
        .max(TAG_TREE_NODES);
    if nodes > budget {
        return Err(decode_err(
            CodecName::J2k,
            format!(
                "JPEG 2000: code-block grids of {nodes} tag tree nodes for {samples} samples \
                 (at most {budget})"
            ),
        ));
    }
    Ok(())
}

pub(super) fn decode(
    env: Env<'_>,
    data: &[u8],
    ycbcr: bool,
    declared: Option<(u32, u32)>,
) -> Result<Tile> {
    check_tag_trees(data)?;
    let img = Image::new(data, &DecodeSettings::default())
        .map_err(|e| decode_err(CodecName::J2k, format!("JPEG 2000: {e:?}")))?;
    let (w, h) = (img.width(), img.height());
    // what the decoder will allocate for, checked again on its own reading of the header
    check_frame(
        CodecName::J2k,
        u64::from(w),
        u64::from(h),
        declared,
        env.limits,
    )?;
    let channels = img.color_space().num_channels() as usize + usize::from(img.has_alpha());
    if channels == 0 || channels as u64 > MAX_COMPONENTS {
        return Err(decode_err(
            CodecName::J2k,
            format!("JPEG 2000: {channels} components"),
        ));
    }
    let px = img
        .decode()
        .map_err(|e| decode_err(CodecName::J2k, format!("JPEG 2000: {e:?}")))?;
    if channels == 3 && !ycbcr {
        return Ok(Tile::vec(w, h, px));
    }
    let mut out = Vec::with_capacity(w as usize * h as usize * 3);
    let t = &env.tables.jpeg2000;
    for p in px.chunks_exact(channels) {
        let v = if channels >= 3 {
            if ycbcr {
                t.rgb(i32::from(p[0]), p[1], p[2])
            } else {
                [p[0], p[1], p[2]]
            }
        } else {
            [p[0]; 3]
        };
        out.extend_from_slice(&v);
    }
    Ok(Tile::vec(w, h, out))
}
