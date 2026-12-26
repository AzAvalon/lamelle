//! The iSyntax XML header: image geometry, codeblock templates, and the index of every codeblock
//! (block header table and seek table in v1, cluster table in v2).

use std::{collections::HashMap, ops::Range};

use base64::Engine;
use bytes::Bytes;

use crate::{
    core::{
        cursor::saturating_usize,
        error::{CorruptKind, Error, Feature, Result, bail, corrupt, unsupported},
        io::{Access, Blob, local_file, read, read_many},
        source::Container,
    },
    formats::{
        fields::{le_u16, le_u32, le_u64},
        properties::{Properties, set_bounds, set_mpp},
        xml::parse_xml,
    },
};

use super::{
    codeblocks::{B, Cb, T, TileCbs, div_trunc, first_valid_coef, tkey},
    envelopes::{self, Polygon},
    reader::Header,
};

pub(super) fn b64(text: &str) -> Result<Vec<u8>> {
    b64_bytes(text.as_bytes())
}

/// [`b64`] of text as bytes (a byte that is not ASCII is no base64 character either way).
pub(super) fn b64_bytes(text: &[u8]) -> Result<Vec<u8>> {
    decode(b64_chars(text))
}

/// The base64 characters of `text`, as [`b64`] decodes them.
fn b64_chars(text: &[u8]) -> Vec<u8> {
    let kept = |c: u8| c.is_ascii_alphanumeric() | matches!(c, b'+' | b'/' | b'=');
    let mut s = Vec::with_capacity(text.len());
    // line by line: tables of 5 to 15 MB, whose lines hold base64 only and are copied whole. The
    // check has no early exit, for the compiler to vectorise it
    let mut rest = text;
    while !rest.is_empty() {
        let end = memchr::memchr(b'\n', rest).unwrap_or(rest.len());
        let (line, after) = rest.split_at(end);
        if line.iter().fold(true, |all, &c| all & kept(c)) {
            s.extend_from_slice(line);
        } else {
            s.extend(line.iter().copied().filter(|&c| kept(c)));
        }
        rest = after.get(1..).unwrap_or_default();
    }
    if s.last() == Some(&b'/') && !s.len().is_multiple_of(4) {
        s.pop();
    }
    // a lone last character holds no byte; two or three are unpadded data, not dropped
    if s.len() % 4 == 1 {
        s.pop();
    }
    s
}

fn decode(mut s: Vec<u8>) -> Result<Vec<u8>> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_PAD_INDIFFERENT};
    STANDARD_PAD_INDIFFERENT
        .decode(&s)
        .or_else(|_| {
            // what decoded before: whole quanta only
            s.truncate(s.len() / 4 * 4);
            STANDARD.decode(&s)
        })
        .map_err(|e| corrupt(CorruptKind::Other, format!("iSyntax base64: {e}")))
}

/// The length of [`b64_bytes`] of `text`, without decoding it when it is plain base64.
pub(super) fn b64_len(text: &[u8]) -> Result<u64> {
    let s = b64_chars(text);
    match plain_len(&s) {
        Some(n) => Ok(n),
        None => Ok(decode(s)?.len() as u64),
    }
}

/// What `s` decodes to when the decoder takes it at once: padding (if any) only at the end and
/// no longer than the last quantum needs, and the unused bits of the last character zero.
/// `None`: decode to know.
fn plain_len(s: &[u8]) -> Option<u64> {
    let pad = s.iter().rev().take_while(|&&c| c == b'=').count();
    let body = &s[..s.len() - pad];
    let rem = body.len() % 4;
    if body.contains(&b'=') || rem == 1 || pad > (4 - rem) % 4 {
        return None;
    }
    if rem != 0 {
        let unused = if rem == 2 { 0x0f } else { 0x03 };
        if b64_value(*body.last()?)? & unused != 0 {
            return None;
        }
    }
    u64::try_from(body.len() / 4 * 3 + rem.saturating_sub(1)).ok()
}

fn b64_value(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// The start of [`b64_bytes`] of `text`: at least `want` bytes, or all of it, and whether it is
/// all. The start decodes alone (whole quanta, no padding), as the whole would begin.
pub(super) fn b64_head(text: &[u8], want: usize) -> Result<(Vec<u8>, bool)> {
    use base64::engine::general_purpose::STANDARD;
    let s = b64_chars(text);
    let n = want.div_ceil(3).saturating_mul(4);
    if n >= s.len() || s[..n].contains(&b'=') {
        return Ok((decode(s)?, true));
    }
    let head = STANDARD
        .decode(&s[..n])
        .map_err(|e| corrupt(CorruptKind::Other, format!("iSyntax base64: {e}")))?;
    Ok((head, false))
}

/// The `u32` at `p` of a decoded table (block header, seek or cluster table); `p` is inside a
/// length checked before reading it.
fn u32_at(b: &[u8], p: usize) -> Result<u32> {
    le_u32(b, p).ok_or_else(truncated)
}

/// The `u64` at `p`, as [`u32_at`].
fn u64_at(b: &[u8], p: usize) -> Result<u64> {
    le_u64(b, p).ok_or_else(truncated)
}

fn truncated() -> Error {
    corrupt(CorruptKind::Other, "iSyntax: truncated header table")
}

/// A block's scale and colour as indices: `None` past `max_scale` or the 3 colours.
fn scale_color(scale: i64, color: i64, max_scale: u32) -> Option<(u32, usize)> {
    let s = u32::try_from(scale).ok().filter(|&s| s <= max_scale)?;
    let c = usize::try_from(color).ok().filter(|&c| c < 3)?;
    Some((s, c))
}

pub(super) fn numsteps(r: &[i64]) -> i64 {
    let (start, step, end) = (i128::from(r[0]), i128::from(r[1]), i128::from(r[2]));
    // in i128: header values are any i64; out-of-range results are refused by the callers
    (((end + step) - start) / if step != 0 { step } else { 1 })
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

pub(super) type Node<'a> = roxmltree::Node<'a, 'a>;

pub(super) fn attr<'a>(n: Node<'a>, name: &str) -> Option<Node<'a>> {
    n.children()
        .find(|c| c.has_tag_name("Attribute") && c.attribute("Name") == Some(name))
}

/// Largest image side and offset, in grid pixels: no level is wider (`MAX_LEVEL_SIDE`).
const MAX_SIDE: i64 = 1 << 31;

/// Most level-0 blocks: real headers declare about 400 000 (161 792 x 94 208 grid pixels).
const MAX_CELLS: i64 = 1 << 26;

/// First matching attribute anywhere below `n`.
pub(super) fn find_attr<'a>(n: Node<'a>, name: &str) -> Option<Node<'a>> {
    n.descendants()
        .find(|c| c.has_tag_name("Attribute") && c.attribute("Name") == Some(name))
}

pub(super) fn objects<'a>(a: Node<'a>) -> impl Iterator<Item = Node<'a>> {
    a.children()
        .filter(|c| c.has_tag_name("Array"))
        .flat_map(|arr| arr.children().filter(|c| c.has_tag_name("DataObject")))
}

pub(super) fn text<'a>(n: Node<'a>) -> &'a str {
    n.text().unwrap_or("")
}

pub(super) fn ints(s: &str) -> Vec<i64> {
    s.split_whitespace()
        .filter_map(|v| v.trim_matches('"').parse().ok())
        .collect()
}

pub(super) fn ranges(obj: Node) -> Vec<Vec<i64>> {
    attr(obj, "UFS_IMAGE_DIMENSION_RANGES")
        .map(|r| {
            objects(r)
                .map(|dr| {
                    dr.children()
                        .find(|c| c.has_tag_name("Attribute"))
                        .map(|a| ints(text(a)))
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn detect(head: &[u8]) -> bool {
    let h = String::from_utf8_lossy(&head[..head.len().min(256)]);
    h.contains("<DataObject ObjectType=\"DPUfsImport\"")
}

/// The bytes of `len` from `offset` that the blob holds: shorter at its end, empty past it.
fn clipped(blob: &dyn Blob, offset: u64, len: usize) -> Range<u64> {
    let start = offset.min(blob.len());
    start..offset.saturating_add(len as u64).min(blob.len())
}

/// The tiles to make room for ahead of a table of at most `codeblocks` codeblocks: a tile has one
/// for each colour, and is on the grid of a level (all the levels hold less than twice the
/// `level0` tiles of the first). At most 2^18, those of a large slide: the table may hold
/// nothing, and its length is the file's word.
fn expected_tiles(codeblocks: usize, level0: i64) -> usize {
    let on_grid = saturating_usize(level0).saturating_mul(2);
    (codeblocks / 3).min(on_grid).min(1 << 18)
}

/// Reads and parses the header: geometry, the codeblock index, properties.
pub(super) async fn parse(blob: &dyn Blob) -> Result<Header> {
    // XML header up to the first 0x04 byte, read in 4 MiB windows. A local file (mapped: the
    // next window at hand; or read with positional reads) is read one window at a time; any
    // other blob (a store) four windows at a time, in one read: headers are 5 to 30 MiB, one
    // round trip instead of two, and the windows past a small header cost bytes, not
    // rounds. Locally they would cost reads of 11 MiB for nothing.
    const WINDOW: usize = 4 << 20;
    const GROUP: u64 = 4;
    let mut header = Vec::new();
    let eot = 'found: loop {
        let at = header.len() as u64;
        let first = clipped(blob, at, WINDOW);
        let n = if blob.try_get(first.clone()).is_some() || local_file(blob) {
            1
        } else {
            GROUP
        };
        let windows: Vec<Range<u64>> = (0..n)
            .map(|i| clipped(blob, at + i * WINDOW as u64, WINDOW))
            .filter(|r| r == &first || !r.is_empty())
            .collect();
        for chunk in read_many(blob, &windows, Access::Metadata).await? {
            if chunk.is_empty() {
                bail!(Other, "iSyntax: no end of header");
            }
            let start = header.len();
            header.extend_from_slice(&chunk);
            if let Some(i) = memchr::memchr(4, &header[start..]) {
                break 'found start + i;
            }
        }
        if header.len() > 256 << 20 {
            bail!(Other, "iSyntax: header too large");
        }
    };
    let data_offset = eot as u64 + 1;
    let mut end = eot;
    while end > 0 && matches!(header[end - 1], b'\r' | b'\n' | 0) {
        end -= 1;
    }
    let xml = std::str::from_utf8(&header[..end])
        .map_err(|_| corrupt(CorruptKind::Other, "iSyntax: header is not UTF-8"))?;
    // no DTD (the headers have none): entities could hide nesting from the depth check
    let doc = parse_xml(xml, "iSyntax XML")?;
    let root = doc.root_element();
    let major: i64 = attr(root, "PIM_DP_UFS_INTERFACE_VERSION")
        .map(text)
        .and_then(|v| v.trim_matches('"').split('.').next()?.parse().ok())
        .unwrap_or(5);
    let images: Vec<Node> = attr(root, "PIM_DP_SCANNED_IMAGES")
        .map(|a| objects(a).collect())
        .unwrap_or_default();
    let image_type = |im: &Node| {
        attr(*im, "PIM_DP_IMAGE_TYPE")
            .map(text)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let wsi = *images
        .iter()
        .find(|im| image_type(im) == "WSI")
        .ok_or_else(|| corrupt(CorruptKind::Other, "iSyntax: no WSI image"))?;
    let gh = attr(wsi, "UFS_IMAGE_GENERAL_HEADERS")
        .and_then(|a| objects(a).next())
        .ok_or_else(|| corrupt(CorruptKind::Other, "iSyntax: no general header"))?;
    let gr = ranges(gh);
    if gr.len() < 4 || gr.iter().take(4).any(|r| r.len() < 3) {
        bail!(Other, "iSyntax: bad general header ranges");
    }
    let (offset_x, offset_y) = (gr[0][0], gr[1][0]);
    let (wip, hip) = (numsteps(&gr[0]), numsteps(&gr[1]));
    let n_levels = numsteps(&gr[3]);
    let Some(n_levels) = u32::try_from(n_levels)
        .ok()
        .filter(|n| (1..=16).contains(n))
    else {
        bail!(Other, "iSyntax: {n_levels} levels");
    };
    // the geometry the block coordinates are reduced with: in range, so that no sum overflows
    if !(1..=MAX_SIDE).contains(&wip)
        || !(1..=MAX_SIDE).contains(&hip)
        || !(-MAX_SIDE..=MAX_SIDE).contains(&offset_x)
        || !(-MAX_SIDE..=MAX_SIDE).contains(&offset_y)
    {
        bail!(
            Other,
            "iSyntax: image of {wip}x{hip} at ({offset_x}, {offset_y})"
        );
    }
    let max_scale = n_levels - 1;
    let pad = (3i64 << n_levels) - 3;
    let (width, height) = (wip - 2 * pad, hip - 2 * pad);
    if width < 1 || height < 1 {
        bail!(
            Other,
            "iSyntax: image of {wip}x{hip} with {pad} pixels of padding a side"
        );
    }
    let templates: Vec<Node> = attr(wsi, "UFS_IMAGE_BLOCK_HEADER_TEMPLATES")
        .map(|a| objects(a).collect())
        .unwrap_or_default();
    let t0 = templates
        .first()
        .ok_or_else(|| corrupt(CorruptKind::Other, "iSyntax: no block template"))?;
    let bsize = numsteps(
        ranges(*t0)
            .first()
            // start, step, end: as the general header's ranges
            .filter(|r| r.len() >= 3)
            .ok_or_else(|| corrupt(CorruptKind::Other, "iSyntax: template ranges"))?,
    );
    if bsize != B as i64 {
        return Err(unsupported(
            Container::Isyntax,
            Feature::Layout(format!("codeblock size {bsize}").into()),
        ));
    }
    let version = match attr(*t0, "UFS_IMAGE_BLOCK_COMPRESSION_METHOD")
        .map(text)
        .map(str::trim)
    {
        Some("16") => 1,
        Some("19") => 2,
        m => {
            return Err(unsupported(
                Container::Isyntax,
                Feature::Compression(format!("compression {m:?}").into()),
            ));
        }
    };
    let tsz = T as i64;
    let gw0 = ((wip + ((B as i64) << n_levels) - 1) / ((B as i64) << n_levels)) << (n_levels - 1);
    let gh0 = ((hip + ((B as i64) << n_levels) - 1) / ((B as i64) << n_levels)) << (n_levels - 1);
    // the presence map and the seektable ids span the level-0 grid
    if gw0 * gh0 > MAX_CELLS {
        bail!(Other, "iSyntax: {gw0}x{gh0} level-0 blocks");
    }

    // the map is made at its size, not grown to it
    let (table, block_bytes) = if major < 100 {
        ("UFS_IMAGE_BLOCK_HEADER_TABLE", 48)
    } else {
        ("UFS_IMAGE_CLUSTER_HEADER_TABLE", 8)
    };
    let table_bytes = attr(wsi, table).map_or(0, |a| text(a).len() / 4 * 3);
    let mut tiles: HashMap<u64, TileCbs> = HashMap::new();
    // the size is a guess from an unchecked file: without the memory, the map grows as it fills
    let _ = tiles.try_reserve(expected_tiles(table_bytes / block_bytes, gw0 * gh0));
    let mut add = |x: i64, y: i64, color: i64, scale: i64, coef: i64, cb: Cb| {
        let Some((s, color)) = scale_color(scale, color, max_scale) else {
            return;
        };
        let o = if coef == 0 {
            first_valid_coef(s) + (1 << s)
        } else {
            first_valid_coef(s)
        };
        // coordinates of v2 clusters are sums of header values: any i64
        let (Some(dx), Some(dy)) = (x.checked_sub(offset_x + o), y.checked_sub(offset_y + o))
        else {
            return;
        };
        let (bx, by) = (div_trunc(dx, tsz << s), div_trunc(dy, tsz << s));
        if !(0..=gw0 >> s).contains(&bx) || !(0..=gh0 >> s).contains(&by) {
            return;
        }
        let e = tiles.entry(tkey(s, bx, by)).or_default();
        if coef == 0 {
            e.ll[color] = Some(cb);
        } else {
            e.h[color] = Some(cb);
        }
    };
    if major < 100 {
        let raw = b64(attr(wsi, "UFS_IMAGE_BLOCK_HEADER_TABLE")
            .map(text)
            .ok_or_else(|| corrupt(CorruptKind::Other, "iSyntax: no block header table"))?)?;
        if raw.len() < 12 {
            bail!(Other, "iSyntax: short block header table");
        }
        let table_size = u32_at(&raw, 0)? as usize;
        let seq = u32_at(&raw, 8)?;
        let full = seq == 72;
        let esz = if full { 80 } else { 48 };
        // whole entries only: a size between two entry counts is a damaged table
        if !table_size.is_multiple_of(esz) {
            bail!(
                Inconsistent,
                "iSyntax: block header table of {table_size} bytes, entries of {esz}"
            );
        }
        let count = table_size.min(raw.len() - 4) / esz;
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let p = 4 + i * esz;
            let c = (0..5)
                .map(|k| u32_at(&raw, p + 16 + 4 * k).map(i64::from))
                .collect::<Result<Vec<i64>>>()?;
            let loc = if full {
                Some((u64_at(&raw, p + 44)?, u64_at(&raw, p + 60)?))
            } else {
                None
            };
            entries.push((c, loc));
        }
        drop(raw);
        if full {
            for (c, loc) in entries {
                let (off, size) = loc.unwrap();
                let Ok(size) = u32::try_from(size) else {
                    bail!(Other, "iSyntax: codeblock of {size} bytes");
                };
                add(c[0], c[1], c[2], c[3], c[4], Cb { offset: off, size });
            }
        } else {
            // offsets and sizes are in the seektable, indexed by block id over the full grid; its
            // head is usually in the last window of the header read
            let at = eot + 1; // `data_offset` in the header bytes
            let head = match header.get(at..at + 8) {
                Some(h) => h.to_vec(),
                None => read(
                    blob,
                    data_offset..data_offset.saturating_add(8),
                    Access::Metadata,
                )
                .await?
                .to_vec(),
            };
            if le_u16(&head, 0) != Some(0x301d) || le_u16(&head, 2) != Some(0x2015) {
                bail!(Other, "iSyntax: no seektable");
            }
            let tc: Vec<i64> = (0..n_levels).map(|s| (gw0 >> s) * (gh0 >> s)).collect();
            let per_color: i64 = tc.iter().sum::<i64>() + tc[max_scale as usize];
            let mut ids: Vec<(i64, usize)> = Vec::with_capacity(entries.len());
            for (i, (c, _)) in entries.iter().enumerate() {
                let (x, y, color, scale, coef) = (c[0], c[1], c[2], c[3], c[4]);
                let Some((s, _)) = scale_color(scale, color, max_scale) else {
                    continue;
                };
                let o = if coef == 0 {
                    first_valid_coef(s) + (1 << s)
                } else {
                    first_valid_coef(s)
                };
                let bx = div_trunc(x - offset_x - o, tsz << s);
                let by = div_trunc(y - offset_y - o, tsz << s);
                // ids index the seektable: blocks far off the grid have none
                if !(0..=gw0 >> s).contains(&bx) || !(0..=gh0 >> s).contains(&by) {
                    continue;
                }
                let base: i64 = tc[..if coef == 0 {
                    s as usize + 1
                } else {
                    s as usize
                }]
                    .iter()
                    .sum();
                ids.push((base + by * (gw0 >> s) + bx + color * per_color, i));
            }
            ids.sort_unstable();
            // stream the seektable (up to tens of MB) in chunks, in block id order; the chunks are
            // known up front, so they are read 32 at a time (concurrently on object stores: 8 at a
            // time took three round trips for a 56 MiB table, a third of the open)
            const CHUNK: i64 = 1 << 16; // entries per read
            let st0 = data_offset + 8;
            let mut spans = Vec::new();
            let mut k = 0;
            while k < ids.len() {
                let first = ids[k].0;
                let last = (first + CHUNK).min(ids.last().unwrap().0 + 1);
                spans.push((first, last));
                while k < ids.len() && ids[k].0 < last {
                    k += 1;
                }
            }
            let mut k = 0;
            for group in spans.chunks(32) {
                let reads: Vec<Range<u64>> = group
                    .iter()
                    // at most `CHUNK` entries of 40 bytes: the length fits `usize`
                    .map(|&(first, last)| {
                        clipped(
                            blob,
                            st0 + first as u64 * 40,
                            saturating_usize((last - first) * 40),
                        )
                    })
                    .collect();
                let got = read_many(blob, &reads, Access::Metadata).await?;
                for (&(first, last), buf) in group.iter().zip(got) {
                    while k < ids.len() && ids[k].0 < last {
                        let q = saturating_usize((ids[k].0 - first) * 40);
                        if q + 40 <= buf.len() {
                            let (off, size) = (u64_at(&buf, q + 16)?, u64_at(&buf, q + 32)?);
                            let c = &entries[ids[k].1].0;
                            if size > 0 {
                                let Ok(size) = u32::try_from(size) else {
                                    bail!(Other, "iSyntax: codeblock of {size} bytes");
                                };
                                add(c[0], c[1], c[2], c[3], c[4], Cb { offset: off, size });
                            }
                        }
                        k += 1;
                    }
                }
            }
        }
    } else {
        // v2: cluster templates give relative block coordinates
        let mut ctemps: Vec<Vec<[i64; 5]>> = Vec::new();
        for t in attr(wsi, "UFS_IMAGE_CLUSTER_HEADER_TEMPLATES")
            .map(|a| objects(a).collect::<Vec<_>>())
            .unwrap_or_default()
        {
            let base: Vec<i64> = ranges(t)
                .iter()
                .map(|r| r.first().copied().unwrap_or(0))
                .collect();
            let order = attr(t, "UFS_IMAGE_DIMENSIONS_IN_CLUSTER")
                .map(|a| ints(text(a)))
                .unwrap_or_default();
            let mut rel = Vec::new();
            for bh in attr(t, "UFS_IMAGE_BLOCK_HEADERS")
                .map(|a| objects(a).collect::<Vec<_>>())
                .unwrap_or_default()
            {
                let raw = attr(bh, "UFS_IMAGE_BLOCK_COORDINATE")
                    .map(|a| ints(text(a)))
                    .unwrap_or_default();
                let mut r = [0i64; 5];
                for (i, v) in base.iter().take(5).enumerate() {
                    r[i] = *v;
                }
                for (d, v) in raw.iter().take(order.len()).enumerate() {
                    if let Some(o) = order.get(d).and_then(|&o| usize::try_from(o).ok())
                        && o < 5
                    {
                        r[o] = r[o].saturating_add(*v);
                    }
                }
                rel.push(r);
            }
            ctemps.push(rel);
        }
        let raw = b64(attr(wsi, "UFS_IMAGE_CLUSTER_HEADER_TABLE")
            .map(text)
            .ok_or_else(|| corrupt(CorruptKind::Other, "iSyntax: no cluster table"))?)?;
        let mut p = 4;
        // lengths are `u32`s from the file: past the end of `raw` they stop the walk, and must
        // not wrap `usize` on a 32-bit target
        while raw.len().saturating_sub(p) >= 8 {
            if le_u16(&raw, p) != Some(0xfffe) || le_u16(&raw, p + 2) != Some(0xe000) {
                break;
            }
            let next = (p + 8).saturating_add(u32_at(&raw, p + 4)? as usize);
            let mut q = p + 8;
            let mut vals: Vec<&[u8]> = Vec::with_capacity(6);
            for _ in 0..6 {
                if q + 8 > raw.len() {
                    bail!(Other, "iSyntax: truncated cluster table");
                }
                let n = u32_at(&raw, q + 4)? as usize;
                vals.push(raw[q + 8..].get(..n).ok_or_else(|| {
                    corrupt(CorruptKind::Other, "iSyntax: truncated cluster table")
                })?);
                q += 8 + n;
            }
            // the walk goes on at `next`: items past it would be read again by the next clusters
            if q > next {
                bail!(
                    Other,
                    "iSyntax: cluster items past the end of their cluster"
                );
            }
            if vals[0].len() < 8 || vals[1].len() < 4 || vals[2].len() < 8 {
                bail!(Other, "iSyntax: bad cluster");
            }
            let (cx, cy) = (
                i64::from(u32_at(vals[0], 0)?),
                i64::from(u32_at(vals[0], 4)?),
            );
            let tid = u32_at(vals[1], 0)? as usize;
            let coff = u64_at(vals[2], 0)?;
            let boffs: Vec<u32> = vals[4]
                .as_chunks()
                .0
                .iter()
                .map(|&c| u32::from_le_bytes(c))
                .collect();
            let bsz: Vec<u32> = vals[5]
                .as_chunks()
                .0
                .iter()
                .map(|&c| u32::from_le_bytes(c))
                .collect();
            if let Some(rel) = ctemps.get(tid) {
                for (j, r) in rel.iter().take(boffs.len().min(bsz.len())).enumerate() {
                    let coef = if r[4] == 3 { 0 } else { 1 };
                    add(
                        cx.saturating_add(r[0]),
                        cy.saturating_add(r[1]),
                        r[2],
                        r[3],
                        coef,
                        Cb {
                            offset: coff.saturating_add(u64::from(boffs[j])),
                            size: bsz[j],
                        },
                    );
                }
            }
            p = next;
        }
    }
    if tiles.is_empty() {
        bail!(Other, "iSyntax: no codeblocks");
    }

    // valid data envelopes: the header's polygons (v2), else the groups of level-0 tiles present
    let envelopes = match find_attr(wsi, "UFS_IMAGE_VALID_DATA_ENVELOPES") {
        Some(a) if objects(a).next().is_some() => {
            // as many as the header's nodes at most
            let polygons = objects(a)
                .map(|e| -> Polygon {
                    attr(e, "UFS_IMAGE_OPP_EXTREME_VERTICES")
                        .map(|v| {
                            objects(v)
                                .filter_map(|o| attr(o, "UFS_IMAGE_OPP_EXTREME_VERTEX"))
                                .map(|a| ints(text(a)))
                                .filter(|p| p.len() >= 2)
                                .map(|p| (p[0], p[1]))
                                .collect()
                        })
                        .unwrap_or_default()
                })
                .collect();
            envelopes::from_header(polygons, pad)
        }
        _ => {
            // at most `MAX_CELLS` blocks (checked above): the indices fit `usize`
            let mut present = vec![false; saturating_usize(gw0 * gh0)];
            for (&k, cbs) in &tiles {
                let (x, y) = ((k & 0xfff_ffff) as i64, ((k >> 28) & 0xff_ffff) as i64);
                let any = cbs.h.iter().chain(&cbs.ll).any(Option::is_some);
                if k >> 56 == 0
                    && any
                    && x < gw0
                    && y < gh0
                    && let Some(p) = present.get_mut(saturating_usize(y * gw0 + x))
                {
                    *p = true;
                }
            }
            envelopes::from_tiles(&present, gw0 as u64, T as i64, pad, width, height)
        }
    };

    // SDK geometry: per-level valid range and API -> grid offset
    let mut dims = Vec::new();
    let mut offsets = Vec::new();
    let mut starts = Vec::new();
    let (mut start, mut end_x, mut end_y) = (0i64, width - 1, height - 1);
    for s in 0..n_levels {
        if s > 0 {
            start = (start + 1) / 2 + 1;
            end_x = (end_x / 2 - 1).max(0);
            end_y = (end_y / 2 - 1).max(0);
        }
        let origin = if s == 0 { 0 } else { first_valid_coef(s - 1) };
        offsets.push(((pad - origin) >> s) + start);
        starts.push(start);
        dims.push((
            (end_x - start + 1).max(1) as u64,
            (end_y - start + 1).max(1) as u64,
        ));
    }
    let mut props = Properties::new();
    // the box around the envelopes, as the Philips SDK and fastslide report the slide's bounds
    if let Some(b) = envelopes::bounds(&envelopes, width, height)
        && (b.x, b.y, b.width as i64, b.height as i64) != (0, 0, width, height)
    {
        set_bounds(&mut props, b);
    }
    let dims_attr = attr(gh, "UFS_IMAGE_DIMENSIONS")
        .map(|a| objects(a).collect::<Vec<_>>())
        .unwrap_or_default();
    let scale_factor = |i: usize| {
        dims_attr
            .get(i)
            .and_then(|d| attr(*d, "UFS_IMAGE_DIMENSION_SCALE_FACTOR"))
            .and_then(|a| text(a).trim().parse::<f64>().ok())
    };
    if let (Some(mx), Some(my)) = (scale_factor(0), scale_factor(1)) {
        set_mpp(&mut props, (mx, my));
    }
    for (name, key) in [
        ("DICOM_MANUFACTURER", "philips.DICOM_MANUFACTURER"),
        (
            "DICOM_MANUFACTURERS_MODEL_NAME",
            "philips.DICOM_MANUFACTURERS_MODEL_NAME",
        ),
        (
            "DICOM_DEVICE_SERIAL_NUMBER",
            "philips.DICOM_DEVICE_SERIAL_NUMBER",
        ),
        ("DICOM_SOFTWARE_VERSIONS", "philips.DICOM_SOFTWARE_VERSIONS"),
        (
            "DICOM_ACQUISITION_DATETIME",
            "philips.DICOM_ACQUISITION_DATETIME",
        ),
        (
            "PIM_DP_UFS_INTERFACE_VERSION",
            "philips.PIM_DP_UFS_INTERFACE_VERSION",
        ),
    ] {
        if let Some(a) = attr(root, name) {
            props.insert(key.into(), text(a).trim().to_string());
        }
    }
    if let Some(d) = find_attr(wsi, "DICOM_DERIVATION_DESCRIPTION") {
        props.insert(
            "philips.DICOM_DERIVATION_DESCRIPTION".into(),
            text(d).trim().to_string(),
        );
    }
    if let Some(b) = attr(root, "PIM_DP_UFS_BARCODE").and_then(|a| b64(text(a)).ok()) {
        props.insert(
            "openslide.barcode".into(),
            String::from_utf8_lossy(&b).trim().to_string(),
        );
    }
    let mut associated = Vec::new();
    for (name, typ) in [("label", "LABELIMAGE"), ("macro", "MACROIMAGE")] {
        if let Some(im) = images.iter().find(|im| image_type(im) == typ)
            && let Some(t) = attr(*im, "PIM_DP_IMAGE_DATA")
                .and_then(|a| a.first_child())
                .filter(|t| t.is_text())
        {
            // the text kept from the header read: reading it again would ask the store for
            // bytes it does not keep (a long metadata read)
            let r = t.range();
            associated.push((
                name.to_string(),
                Bytes::copy_from_slice(&header[r.start..r.end]),
            ));
        }
    }
    drop(doc);
    Ok(Header {
        version,
        max_scale,
        grid0: (gw0 as u64, gh0 as u64),
        tiles,
        offsets,
        starts,
        dims,
        envelopes,
        associated,
        properties: props,
    })
}

#[cfg(test)]
mod tests {
    use crate::formats::stored::Stored;
    use rstest::rstest;

    use super::{
        super::testutil::{X, enc, full_table, seektable, short_table, x},
        *,
    };
    use crate::{
        core::io::{MemBlob, Version},
        formats::watched::Watched,
    };

    const MIB: u64 = 1 << 20;

    /// Room is made for the tiles a table can hold, never more than a fixed number.
    #[rstest]
    #[case::table(3000, 5000, 1000)]
    #[case::grid(3000, 50, 100)]
    #[case::empty(0, 5000, 0)]
    #[case::hostile(usize::MAX, i64::MAX, 1 << 18)]
    fn tiles_expected_of_a_table(
        #[case] codeblocks: usize,
        #[case] level0: i64,
        #[case] want: usize,
    ) {
        assert_eq!(expected_tiles(codeblocks, level0), want);
    }

    /// The characters kept are those a filter of the whole text keeps, whatever ends its lines
    /// and wherever a stray byte is; the padding rules of [`b64`] come after.
    #[rstest]
    #[case::empty(b"", b"")]
    #[case::one_line(b"QUJD", b"QUJD")]
    #[case::lines(b"\nQUJD\nREVG\n\nR0hJ", b"QUJDREVGR0hJ")]
    #[case::carriage_returns(b"QUJD\r\nREVG\r\n", b"QUJDREVG")]
    #[case::stray_bytes(b"QU JD\nRE\xffVG\n\t+/A=", b"QUJDREVG+/A=")]
    #[case::lone_last(b"QUJD\nR", b"QUJD")]
    fn base64_text_loses_only_other_characters(#[case] text: &[u8], #[case] want: &[u8]) {
        assert_eq!(b64_chars(text), want);
    }

    /// The header of `pad` bytes and more, then 20 MiB of data.
    fn long_header(pad: usize) -> Vec<u8> {
        X {
            root: format!("<Attribute Name=\"PAD\">{}</Attribute>", "x".repeat(pad)),
            data: vec![0; 20 << 20],
            ..x()
        }
        .bytes()
    }

    /// On a store the header is read four 4 MiB windows at a time, in one read each, from
    /// where the last read ended, until a window holds its end; nothing is announced ahead
    /// (an announced window would be fetched into the store's blocks and kept). A header of
    /// 5 MiB takes one read, one of 17 MiB two.
    #[rstest]
    #[case::five_mib(5 << 20, &[&[0..4 * MIB, 4 * MIB..8 * MIB, 8 * MIB..12 * MIB, 12 * MIB..16 * MIB][..]])]
    #[case::seventeen_mib(17 << 20, &[
        &[0..4 * MIB, 4 * MIB..8 * MIB, 8 * MIB..12 * MIB, 12 * MIB..16 * MIB][..],
        &[16 * MIB..20 * MIB, 20 * MIB..24 * MIB, 24 * MIB..28 * MIB, 28 * MIB..32 * MIB][..],
    ])]
    fn a_store_reads_the_header_four_windows_at_a_time(
        #[case] pad: usize,
        #[case] want: &[&[Range<u64>]],
    ) {
        let bytes = long_header(pad);
        let blob = Watched::store(bytes);
        let h = crate::core::task::block_on(parse(blob.as_ref())).unwrap();
        assert_eq!(h.version, 1);
        let reads = blob.reads(Access::Metadata);
        let header: Vec<&Vec<Range<u64>>> = reads.iter().take(want.len()).collect();
        assert_eq!(
            header,
            want.iter()
                .map(|w| w.to_vec())
                .collect::<Vec<_>>()
                .iter()
                .collect::<Vec<_>>()
        );
        assert!(
            reads
                .iter()
                .skip(want.len())
                .all(|r| r.iter().all(|r| r.end - r.start <= 64 << 10)),
            "{reads:?}"
        );
        assert!(blob.advice().is_empty());
    }

    /// A local file is read one window at a time, not four: a mapped one, whose bytes are at
    /// hand, and one read with positional reads, known by its version.
    #[rstest]
    #[allow(
        clippy::single_range_in_vec_init,
        reason = "each read is a batch of one range"
    )]
    fn a_local_file_reads_the_header_one_window_at_a_time(#[values(true, false)] at_hand: bool) {
        let bytes = long_header(9 << 20);
        let version = Version::Local {
            dev: 1,
            ino: 2,
            len: bytes.len() as u64,
            mtime: 0,
            ctime: 0,
        };
        let blob = Watched::new(MemBlob::new(bytes).with_version(version), at_hand);
        crate::core::task::block_on(parse(&blob)).unwrap();
        // what is at hand is looked at once before it is read
        let mut reads = blob.reads(Access::Metadata);
        reads.dedup();
        assert_eq!(
            reads[..3].concat(),
            [0..4 * MIB, 4 * MIB..8 * MIB, 8 * MIB..12 * MIB]
        );
    }

    /// The label's and the macro's text is kept from the header read: reading them asks the
    /// file for nothing.
    #[test]
    fn associated_text_is_kept_from_the_header() {
        let label = "QUJD";
        let h = X {
            images: format!(
                "<DataObject ObjectType=\"DPScannedImage\">\
                 <Attribute Name=\"PIM_DP_IMAGE_TYPE\">LABELIMAGE</Attribute>\
                 <Attribute Name=\"PIM_DP_IMAGE_DATA\">{label}</Attribute></DataObject>"
            ),
            ..x()
        }
        .parse()
        .unwrap();
        assert_eq!(h.associated.len(), 1);
        assert_eq!(
            (h.associated[0].0.as_str(), &h.associated[0].1[..]),
            ("label", label.as_bytes())
        );
    }

    #[rstest]
    #[case::plain("QUJD", b"ABC")]
    #[case::padded_one("QUI=", b"AB")]
    #[case::padded_two("QQ==", b"A")]
    #[case::whitespace_and_newlines(" QU\r\nJD\t", b"ABC")]
    #[case::quotes_and_unicode("\"QU\u{e9}JD\"", b"ABC")]
    #[case::trailing_slash("QUJD/", b"ABC")]
    #[case::trailing_garbage_quantum("QUJDQ", b"ABC")]
    #[case::empty("", b"")]
    #[case::only_noise("!!! ???", b"")]
    // unpadded base64 keeps its last bytes
    #[case::unpadded_two_bytes("QUI", b"AB")]
    #[case::unpadded_one_byte("QUJDQQ", b"ABCA")]
    fn base64_text(#[case] text: &str, #[case] want: &[u8]) {
        assert_eq!(b64(text).unwrap(), want);
    }

    #[rstest]
    #[case::padding_inside("QQ==QUJD")]
    #[case::padding_first("====")]
    #[case::three_pads("Q===")]
    fn base64_refused(#[case] text: &str) {
        let e = b64(text).unwrap_err();
        assert!(matches!(e, Error::Corrupt(_)), "{e}");
        assert!(e.to_string().contains("iSyntax base64"), "{e}");
    }

    /// `b64_len` is the length `b64` decodes to, and fails where it fails, on the cases above
    /// and on texts made of every awkward character.
    #[test]
    fn base64_length_without_decoding() {
        let mut texts: Vec<Vec<u8>> = [
            "QUI=",
            "QQ==",
            "QUJD/",
            "QUJDQ",
            "",
            "QUI",
            "QUJDQQ",
            "QQ==QUJD",
            "====",
            "Q===",
            "QR==",
            "QUJ=",
            "QUK",
            "QQ=",
            "QUI==",
            "QUJDQUI=",
            "\"QU\u{e9}JD\"",
        ]
        .iter()
        .map(|t| t.as_bytes().to_vec())
        .collect();
        // a fixed pseudo-random walk over the characters that matter
        let alphabet = b"AQgw/+=9z \n\xe9";
        let mut x = 0x9e37_79b9_u32;
        for len in 0..400 {
            let t = (0..len % 23)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    alphabet[x as usize % alphabet.len()]
                })
                .collect();
            texts.push(t);
        }
        for t in &texts {
            match (b64_bytes(t), b64_len(t)) {
                (Ok(b), Ok(n)) => assert_eq!(b.len() as u64, n, "{t:?}"),
                (Err(_), Err(_)) => {}
                (b, n) => panic!("{t:?}: decode {b:?}, length {n:?}"),
            }
        }
    }

    /// The start of a text decodes as the whole begins; past the end (or at padding) it is the
    /// whole.
    #[rstest]
    #[case::start("QUJDREVG", 2, b"ABC", false)]
    #[case::exact("QUJDREVG", 3, b"ABC", false)]
    #[case::next_quantum("QUJDREVG", 4, b"ABCDEF", true)]
    #[case::past_the_end("QUJD", 100, b"ABC", true)]
    #[case::at_padding("QUI=", 1, b"AB", true)]
    #[case::noise_between("QU\nJD RE\tVG", 3, b"ABC", false)]
    fn base64_head(
        #[case] text: &str,
        #[case] want: usize,
        #[case] head: &[u8],
        #[case] whole: bool,
    ) {
        let (h, w) = b64_head(text.as_bytes(), want).unwrap();
        assert_eq!((h.as_slice(), w), (head, whole));
    }

    #[rstest]
    #[case::unit(&[0, 1, 261], 262)]
    #[case::step_two(&[0, 2, 10], 6)]
    #[case::offset(&[-3, 1, 3], 7)]
    #[case::one(&[5, 3, 5], 1)]
    #[case::empty(&[0, 1, -1], 0)]
    #[case::negative_step(&[10, -1, 0], 11)]
    #[case::zero_step(&[0, 0, 5], 5)]
    #[case::clamped_high(&[i64::MIN, 1, i64::MAX], i64::MAX)]
    #[case::clamped_low(&[i64::MAX, 1, i64::MIN], i64::MIN)]
    #[case::extra_values(&[0, 1, 1, 99], 2)]
    fn steps_of_a_range(#[case] r: &[i64], #[case] want: i64) {
        assert_eq!(numsteps(r), want);
    }

    #[rstest]
    #[case::spaces("1 2 3", &[1, 2, 3])]
    #[case::quoted("\"4\" \"5\"", &[4, 5])]
    #[case::tabs_and_newlines("1\t2\r\n3", &[1, 2, 3])]
    #[case::negative("-7 -0", &[-7, 0])]
    #[case::limits("-9223372036854775808 9223372036854775807", &[i64::MIN, i64::MAX])]
    // values that are not integers are dropped: the next ones shift into their place
    #[case::not_an_integer("1 x 3", &[1, 3])]
    #[case::past_i64("9223372036854775808 1", &[1])]
    #[case::fraction("1.5 2", &[2])]
    #[case::empty("", &[])]
    fn integer_lists(#[case] s: &str, #[case] want: &[i64]) {
        assert_eq!(ints(s), want);
    }

    #[rstest]
    #[case::at_the_start(b"<DataObject ObjectType=\"DPUfsImport\">".to_vec(), true)]
    #[case::after_the_declaration([&b"<?xml version=\"1.0\" ?>\r\n"[..], b"<DataObject ObjectType=\"DPUfsImport\">"].concat(), true)]
    #[case::cut_by_the_256_bytes([vec![b' '; 230], b"<DataObject ObjectType=\"DPUfsImport\">".to_vec()].concat(), false)]
    #[case::other_object(b"<DataObject ObjectType=\"DPScannedImage\">".to_vec(), false)]
    #[case::empty(Vec::new(), false)]
    fn detection(#[case] head: Vec<u8>, #[case] want: bool) {
        assert_eq!(detect(&head), want);
    }

    fn cb(h: &Header, s: u32, x: i64, y: i64) -> TileCbs {
        *h.tiles.get(&tkey(s, x, y)).expect("no tile")
    }

    fn cbs(v: [Option<(u64, u32)>; 3]) -> [Option<(u64, u32)>; 3] {
        v
    }

    fn of(c: [Option<Cb>; 3]) -> [Option<(u64, u32)>; 3] {
        c.map(|c| c.map(|c| (c.offset, c.size)))
    }

    #[test]
    fn full_block_table() {
        let h = X {
            table: enc(&full_table(&[
                ([1, 1, 0, 0, 1], 100, 10),
                ([1, 1, 2, 0, 1], 200, 20),
                ([2, 2, 1, 0, 0], 300, 30),
                // the next tile, one too far, and of a colour or scale that is not there
                ([257, 1, 0, 0, 1], 400, 40),
                ([1 + 3 * 256, 1, 0, 0, 1], 500, 50),
                ([1, 1, 3, 0, 1], 600, 60),
                ([1, 1, 0, 1, 1], 700, 70),
            ])),
            ..x()
        }
        .parse()
        .unwrap();
        assert_eq!((h.version, h.max_scale, h.grid0), (1, 0, (2, 2)));
        assert_eq!(h.tiles.len(), 2);
        let t = cb(&h, 0, 0, 0);
        assert_eq!(of(t.h), cbs([Some((100, 10)), None, Some((200, 20))]));
        assert_eq!(of(t.ll), cbs([None, Some((300, 30)), None]));
        assert_eq!(of(cb(&h, 0, 1, 0).h), cbs([Some((400, 40)), None, None]));
        assert_eq!(h.dims, vec![(256, 256)]);
        assert_eq!((h.offsets.clone(), h.starts.clone()), (vec![3], vec![0]));
    }

    /// The 48-byte table: offsets and sizes from the seektable after the header, by block id
    /// (H blocks of level 0 first, then the LL ones; 8 ids a colour here: 4 + 4).
    #[test]
    fn seektable_block_ids() {
        let mut st = vec![(0, 0); 16];
        st[0] = (100, 10);
        st[3] = (130, 13);
        st[4] = (200, 20);
        st[8] = (900, 90);
        let h = X {
            table: enc(&short_table(&[
                [1, 1, 0, 0, 1],
                [257, 257, 0, 0, 1],
                [2, 2, 0, 0, 0],
                [1, 1, 1, 0, 1],
                // id 1: size 0, no codeblock
                [257, 1, 0, 0, 1],
            ])),
            data: seektable(&st),
            ..x()
        }
        .parse()
        .unwrap();
        assert_eq!(h.tiles.len(), 2);
        let t = cb(&h, 0, 0, 0);
        assert_eq!(of(t.h), cbs([Some((100, 10)), Some((900, 90)), None]));
        assert_eq!(of(t.ll), cbs([Some((200, 20)), None, None]));
        assert_eq!(of(cb(&h, 0, 1, 1).h), cbs([Some((130, 13)), None, None]));
    }

    #[rstest]
    #[case::no_magic(vec![0; 64], "iSyntax: no seektable")]
    #[case::cut_magic(vec![0x1d, 0x30, 0x15], "outside a blob")]
    #[case::codeblock_over_4_gib(seektable(&[(0, 1 << 32)]), "iSyntax: codeblock of 4294967296 bytes")]
    // entries the seektable does not reach: no codeblock
    #[case::table_cut(seektable(&[]), "iSyntax: no codeblocks")]
    #[case::all_sizes_zero(seektable(&[(5, 0)]), "iSyntax: no codeblocks")]
    fn seektable_refused(#[case] data: Vec<u8>, #[case] what: &str) {
        let e = X {
            table: enc(&short_table(&[[1, 1, 0, 0, 1]])),
            data,
            ..x()
        }
        .parse()
        .err()
        .unwrap();
        assert!(e.to_string().contains(what), "{e}");
    }

    /// An image as wide or as high as its padding (3 pixels a side with one level, 765 with eight)
    /// has no pixel, and is refused; one pixel more opens.
    #[rstest]
    #[case::one_pixel(1, (7, 7), true)]
    #[case::no_width(1, (6, 262), false)]
    #[case::no_height(1, (262, 6), false)]
    #[case::negative(8, (100, 100), false)]
    fn an_image_of_padding_alone_is_refused(
        #[case] levels: u32,
        #[case] size: (i64, i64),
        #[case] opens: bool,
    ) {
        let got = X {
            levels,
            size,
            ..x()
        }
        .parse();
        match got {
            Ok(h) => {
                assert!(opens);
                assert_eq!(h.dims, [(1, 1)]);
            }
            Err(e) => {
                assert!(!opens, "{e}");
                assert!(e.to_string().contains("of padding a side"), "{e}");
            }
        }
    }

    /// The codeblock size from the template's first range, which must have its three values.
    #[rstest]
    #[case::size_64("0 1 63", "codeblock size 64")]
    #[case::size_129("0 1 128", "codeblock size 129")]
    // a range of two values, or none, is an error, not a panic
    #[case::two_values("0 1", "template ranges")]
    #[case::no_values("", "template ranges")]
    fn template_ranges(#[case] range: &'static str, #[case] what: &str) {
        let r = std::panic::catch_unwind(|| {
            X {
                template_range: range,
                ..x()
            }
            .parse()
            .err()
            .map(|e| e.to_string())
        });
        let e = r.expect("the parse panicked").expect("parsed");
        assert!(e.contains(what), "{e}");
    }

    /// A v2 cluster template: base coordinates (first value of each range), the order the block
    /// coordinates fill them in, the blocks' relative coordinates.
    fn template(base: [i64; 5], order: &str, blocks: &[&str]) -> String {
        let ranges: String = base
            .iter()
            .map(|b| {
                format!(
                    "<DataObject><Attribute Name=\"UFS_IMAGE_DIMENSION_RANGE\">{b} 1 {b}\
                     </Attribute></DataObject>"
                )
            })
            .collect();
        let blocks: String = blocks
            .iter()
            .map(|c| {
                format!(
                    "<DataObject><Attribute Name=\"UFS_IMAGE_BLOCK_COORDINATE\">{c}</Attribute>\
                     </DataObject>"
                )
            })
            .collect();
        format!(
            "<DataObject>\
             <Attribute Name=\"UFS_IMAGE_DIMENSION_RANGES\"><Array>{ranges}</Array></Attribute>\
             <Attribute Name=\"UFS_IMAGE_DIMENSIONS_IN_CLUSTER\">{order}</Attribute>\
             <Attribute Name=\"UFS_IMAGE_BLOCK_HEADERS\"><Array>{blocks}</Array></Attribute>\
             </DataObject>"
        )
    }

    /// One cluster of the table: position, template, offset, block offsets and sizes.
    fn cluster(cx: u32, cy: u32, tid: u32, coff: u64, boffs: &[u32], sizes: &[u32]) -> Vec<u8> {
        let vals: [Vec<u8>; 6] = [
            [cx.to_le_bytes(), cy.to_le_bytes()].concat(),
            tid.to_le_bytes().to_vec(),
            coff.to_le_bytes().to_vec(),
            Vec::new(),
            boffs.iter().flat_map(|v| v.to_le_bytes()).collect(),
            sizes.iter().flat_map(|v| v.to_le_bytes()).collect(),
        ];
        let mut body = Vec::new();
        for v in &vals {
            body.extend_from_slice(&[0; 4]);
            body.extend_from_slice(&(v.len() as u32).to_le_bytes());
            body.extend_from_slice(v);
        }
        let mut c = vec![0xfe, 0xff, 0x00, 0xe0];
        c.extend_from_slice(&(body.len() as u32).to_le_bytes());
        c.extend_from_slice(&body);
        c
    }

    /// `n` clusters of 8 bytes each. Their first items all run to one tail holding the other five,
    /// the block offsets and sizes 1 MB in all: every cluster would read them again.
    fn overlapping_clusters(n: u32) -> Vec<u8> {
        let mut c = Vec::new();
        for i in 1..=n {
            c.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0, 8, 0, 0, 0, 0, 0, 0, 0]);
            // the 16 bytes of each cluster after this one, and the 8 of the position
            c.extend_from_slice(&((n - i) * 16 + 8).to_le_bytes());
        }
        // from the value of the first item on
        c.extend_from_slice(&cluster(0, 0, 0, 0, &[0; 1 << 17], &[1; 1 << 17])[16..]);
        c
    }

    fn v2(templates: &[String], clusters: &[Vec<u8>]) -> X {
        let mut table = vec![0u8; 4];
        clusters.iter().for_each(|c| table.extend_from_slice(c));
        X {
            version: "100.5",
            clusters: Some((templates.concat(), enc(&table))),
            ..x()
        }
    }

    #[test]
    fn v2_clusters() {
        // coordinates x, y, colour, scale, coefficient (3: LL); the base adds 1 to x and y
        let t0 = template(
            [1, 1, 0, 0, 0],
            "0 1 2 3 4",
            &["0 0 0 0 0", "0 0 1 0 0", "1 1 2 0 3"],
        );
        // dimensions filled in another order: colour first, then x
        let t1 = template([0, 0, 0, 0, 0], "2 0", &["1 257"]);
        let h = v2(
            &[t0, t1],
            &[
                cluster(0, 0, 0, 1000, &[0, 10, 20], &[5, 6, 7]),
                // block 2 dropped: fewer sizes than blocks
                cluster(256, 0, 0, 2000, &[1, 2, 3], &[8, 9]),
                cluster(0, 1, 1, 3000, &[4], &[11]),
                // a template that is not there: skipped
                cluster(0, 0, 9, 0, &[0], &[1]),
            ],
        )
        .parse()
        .unwrap();
        assert_eq!(h.version, 1);
        assert_eq!(h.tiles.len(), 2);
        let t = cb(&h, 0, 0, 0);
        assert_eq!(of(t.h), cbs([Some((1000, 5)), Some((1010, 6)), None]));
        assert_eq!(of(t.ll), cbs([None, None, Some((1020, 7))]));
        // cluster 1, then the colour-1 block of cluster 2 (x 257: tile 1) replacing its own
        assert_eq!(
            of(cb(&h, 0, 1, 0).h),
            cbs([Some((2001, 8)), Some((3004, 11)), None])
        );
    }

    #[rstest]
    #[case::truncated_header({ let mut c = cluster(0, 0, 0, 0, &[0], &[1]); c.truncate(20); c }, "iSyntax: truncated cluster table")]
    #[case::truncated_value({ let mut c = cluster(0, 0, 0, 0, &[0], &[1]); c.pop(); c }, "iSyntax: truncated cluster table")]
    #[case::value_length_max({ let mut c = cluster(0, 0, 0, 0, &[0], &[1]); c[12..16].copy_from_slice(&u32::MAX.to_le_bytes()); c }, "iSyntax: truncated cluster table")]
    #[case::short_position({ let mut c = cluster(0, 0, 0, 0, &[0], &[1]); c[12..16].copy_from_slice(&4u32.to_le_bytes()); c.drain(20..24); c }, "iSyntax: bad cluster")]
    #[case::items_past_the_cluster({ let mut c = cluster(0, 0, 0, 0, &[0], &[1]); let n = c.len() as u32 - 9; c[4..8].copy_from_slice(&n.to_le_bytes()); c }, "iSyntax: cluster items past the end of their cluster")]
    #[case::overlapping_clusters(
        overlapping_clusters(4000),
        "iSyntax: cluster items past the end of their cluster"
    )]
    #[case::not_a_cluster(vec![0; 64], "iSyntax: no codeblocks")]
    #[case::empty(Vec::new(), "iSyntax: no codeblocks")]
    fn v2_cluster_tables_refused(#[case] c: Vec<u8>, #[case] what: &str) {
        let t = template([1, 1, 0, 0, 0], "0 1 2 3 4", &["0 0 0 0 0"]);
        let e = v2(&[t], &[c]).parse().err().unwrap();
        assert_eq!(e.to_string(), format!("corrupt file: {what}"));
    }

    /// A v2 cluster table cut at every byte, and each of its length fields set to `u32::MAX`:
    /// the parse fails or succeeds as the recorded open of the same file, with the same
    /// message; never a panic.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn v2_cluster_tables_cut_anywhere() {
        let t = template(
            [1, 1, 0, 0, 0],
            "0 1 2 3 4",
            &["0 0 0 0 0", "0 0 1 0 0", "1 1 2 0 3"],
        );
        let c = [
            cluster(0, 0, 0, 1000, &[0, 10, 20], &[5, 6, 7]),
            cluster(256, 0, 0, 2000, &[1, 2, 3], &[8, 9]),
        ]
        .concat();
        let dir = lamelle_testkit::slides::TempDir::new("isyntax-v2-clusters");
        let path = dir.0.join("s.i2syntax");
        let mut rec = golden_summary_many!("isyntax", "clusters");
        let ledger = golden_many!("isyntax", "clusters");
        let mut check = |c: Vec<u8>, what: &str| {
            let x = v2(std::slice::from_ref(&t), &[c]);
            std::fs::write(&path, x.bytes()).unwrap();
            rec.add(what, &path);
            let gold = Stored::open(&ledger, &path, Some(what))
                .map(drop)
                .map_err(|e| e.to_string());
            let got = x.parse().map(drop).map_err(|e| e.to_string());
            assert_eq!(got, gold, "{what}");
        };
        for n in 0..=c.len() {
            check(c[..n].to_vec(), &format!("cut at {n}"));
        }
        // each length field (the item's, then the six values') at u32::MAX
        let mut at = 4;
        for k in 0..7 {
            let mut d = c.clone();
            d[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            check(d, &format!("length {k} at {at}"));
            let len = u32::from_le_bytes(c[at..at + 4].try_into().unwrap()) as usize;
            at = if k == 0 { at + 8 } else { at + 4 + len + 4 };
        }
        rec.finish();
    }

    /// Cluster coordinates near the i64 and u32 limits: no overflow, the block is off the grid.
    #[test]
    fn v2_coordinates_at_the_limits() {
        let t = template(
            [i64::MAX, i64::MIN, 0, 0, 0],
            "0 1 2 3 4",
            &["9223372036854775807 -9223372036854775808 0 0 0"],
        );
        let near = template([1, 1, 0, 0, 0], "0 1 2 3 4", &["0 0 0 0 0"]);
        let e = v2(
            &[t],
            &[cluster(u32::MAX, u32::MAX, 0, u64::MAX, &[u32::MAX], &[1])],
        )
        .parse()
        .err()
        .unwrap();
        assert_eq!(e.to_string(), "corrupt file: iSyntax: no codeblocks");
        // the offset saturates
        let h = v2(&[near], &[cluster(0, 0, 0, u64::MAX, &[u32::MAX], &[1])])
            .parse()
            .unwrap();
        assert_eq!(
            of(cb(&h, 0, 0, 0).h),
            cbs([Some((u64::MAX, 1)), None, None])
        );
    }
}
