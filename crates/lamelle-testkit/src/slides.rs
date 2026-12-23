//! Slides written on the fly (TIFF, CZI, NGR, VMU), and where the real slides are when present.

use std::{
    io::Write,
    ops::Deref,
    path::{Path, PathBuf},
};

use flate2::write::ZlibEncoder;

/// The directory of this user's own the library keeps its files in inside `dir` (disk cache,
/// open traces): `dir/lamelle-<uid>`, `dir` made by this process (its owner is the user).
#[cfg(unix)]
pub fn private_dir(dir: &Path) -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let base = dir.ancestors().find(|a| a.exists()).unwrap();
    dir.join(format!(
        "lamelle-{}",
        std::fs::metadata(base).unwrap().uid()
    ))
}

/// Tiled, uncompressed RGB classic TIFF of `w`x`h` with `t`x`t` tiles; pixel (x, y) = (x, y, x^y).
pub fn tiff_bytes(w: u32, h: u32, t: u32) -> Vec<u8> {
    tiled_tiff(w, h, t, &[], |c, r| {
        let mut d = Vec::with_capacity((t * t * 3) as usize);
        for y in 0..t {
            for x in 0..t {
                let (gx, gy) = (c * t + x, r * t + y);
                d.extend_from_slice(&[gx as u8, gy as u8, (gx ^ gy) as u8]);
            }
        }
        d
    })
}

/// Tiled classic TIFF of `w`x`h` with `t`x`t` tiles, `tile(col, row)` the bytes of each; RGB
/// uncompressed tags unless `tags` (tag, type, count, inline value) replaces or adds some.
pub fn tiled_tiff(
    w: u32,
    h: u32,
    t: u32,
    tags: &[(u16, u16, u32, u32)],
    tile: impl Fn(u32, u32) -> Vec<u8>,
) -> Vec<u8> {
    let (tx, ty) = (w.div_ceil(t), h.div_ceil(t));
    let n = (tx * ty) as usize;
    let mut data = Vec::new();
    let (mut offsets, mut counts) = (Vec::new(), Vec::new());
    let header = 8u32;
    for r in 0..ty {
        for c in 0..tx {
            let d = tile(c, r);
            offsets.push(header + data.len() as u32);
            counts.push(d.len() as u32);
            data.extend_from_slice(&d);
        }
    }
    let ifd_at = header + data.len() as u32;
    let mut entries: Vec<(u16, u16, u32, u32)> = vec![
        (256, 4, 1, w),
        (257, 4, 1, h),
        (258, 3, 1, 8),
        (259, 3, 1, 1),
        (262, 3, 1, 2),
        (277, 3, 1, 3),
        (284, 3, 1, 1),
        (322, 3, 1, t),
        (323, 3, 1, t),
        (324, 4, n as u32, 0), // patched below
        (325, 4, n as u32, 0),
    ];
    for e in tags {
        entries.retain(|o| o.0 != e.0);
        entries.push(*e);
    }
    entries.sort_by_key(|e| e.0);
    let arrays_at = ifd_at + 2 + 12 * entries.len() as u32 + 4;
    let mut f: Vec<u8> = Vec::new();
    f.extend_from_slice(b"II*\0");
    f.extend_from_slice(&ifd_at.to_le_bytes());
    f.extend_from_slice(&data);
    f.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for (tag, typ, count, v) in &entries {
        let v = match (*tag, n) {
            (324, 1) => offsets[0],
            (325, 1) => counts[0],
            (324, _) => arrays_at,
            (325, _) => arrays_at + 4 * n as u32,
            _ => *v,
        };
        f.extend_from_slice(&tag.to_le_bytes());
        f.extend_from_slice(&typ.to_le_bytes());
        f.extend_from_slice(&count.to_le_bytes());
        f.extend_from_slice(&v.to_le_bytes());
    }
    f.extend_from_slice(&0u32.to_le_bytes());
    for o in offsets.iter().chain(&counts) {
        f.extend_from_slice(&o.to_le_bytes());
    }
    f
}

/// [`tiled_tiff`] with ASCII tags too: `strings` (tag, text) are written after everything else.
/// Texts must be longer than 3 bytes (4 with their NUL do not fit in the entry).
pub fn tiled_tiff_strings(
    w: u32,
    h: u32,
    t: u32,
    strings: &[(u16, &str)],
    tile: impl Fn(u32, u32) -> Vec<u8>,
) -> Vec<u8> {
    let tags = |at: u32| {
        let mut at = at;
        let mut tags = Vec::new();
        for (tag, s) in strings {
            assert!(s.len() > 3, "{s:?} would be inline");
            tags.push((*tag, 2, s.len() as u32 + 1, at));
            at += s.len() as u32 + 1;
        }
        tags
    };
    // the same layout with any offsets: the first pass gives where the texts start
    let end = tiled_tiff(w, h, t, &tags(0), &tile).len() as u32;
    let mut f = tiled_tiff(w, h, t, &tags(end), &tile);
    for (_, s) in strings {
        f.extend_from_slice(s.as_bytes());
        f.push(0);
    }
    f
}

/// One directory of [`tiff_dirs`]: uncompressed tiles of the [`pixel`] pattern sampled every
/// `scale` pixels, with its SubIFDs.
pub struct Dir {
    pub w: u32,
    pub h: u32,
    pub tile: u32,
    /// Level-0 pixels per pixel: pixel (x, y) holds [`pixel`] (x * scale, y * scale).
    pub scale: u32,
    /// 3 (RGB) or 1 (grey: the red value).
    pub spp: u16,
    /// Samples in separate planes (planar configuration 2).
    pub planar: bool,
    pub desc: Option<String>,
    /// Other ASCII tags (vendor metadata).
    pub ascii: Vec<(u16, String)>,
    pub subs: Vec<Dir>,
}

impl Dir {
    /// An interleaved RGB directory without SubIFDs.
    pub fn rgb(w: u32, h: u32, tile: u32, scale: u32) -> Dir {
        Dir {
            w,
            h,
            tile,
            scale,
            spp: 3,
            planar: false,
            desc: None,
            ascii: Vec::new(),
            subs: Vec::new(),
        }
    }
}

enum Val {
    Short(u16),
    Long(u32),
    Shorts(Vec<u16>),
    Longs(Vec<u32>),
    Ascii(Vec<u8>),
    /// TIFF type IFD (13).
    Ifds(Vec<u32>),
}

/// Little-endian classic TIFF of the `dirs` chain, each with its SubIFDs.
pub fn tiff_dirs(dirs: &[Dir]) -> Vec<u8> {
    let mut f = b"II*\0\0\0\0\0".to_vec();
    let mut next = 0;
    for d in dirs.iter().rev() {
        next = write_dir(&mut f, d, next);
    }
    f[4..8].copy_from_slice(&next.to_le_bytes());
    f
}

fn write_dir(f: &mut Vec<u8>, d: &Dir, next: u32) -> u32 {
    let subs: Vec<u32> = d.subs.iter().map(|s| write_dir(f, s, 0)).collect();
    let (tx, ty) = (d.w.div_ceil(d.tile), d.h.div_ceil(d.tile));
    let planes = if d.planar { u32::from(d.spp) } else { 1 };
    let per_pixel = if d.planar { 1 } else { d.spp as usize };
    let (mut offsets, mut counts) = (Vec::new(), Vec::new());
    for plane in 0..planes {
        for r in 0..ty {
            for c in 0..tx {
                offsets.push(f.len() as u32);
                for y in 0..d.tile {
                    for x in 0..d.tile {
                        let (gx, gy) = ((c * d.tile + x) * d.scale, (r * d.tile + y) * d.scale);
                        let p = pixel(i64::from(gx), i64::from(gy));
                        if d.planar {
                            f.push(p[plane as usize]);
                        } else {
                            f.extend_from_slice(&p[..per_pixel]);
                        }
                    }
                }
                counts.push(f.len() as u32 - offsets[offsets.len() - 1]);
            }
        }
    }
    let mut entries = vec![
        (256, Val::Long(d.w)),
        (257, Val::Long(d.h)),
        (
            258,
            if d.spp == 1 {
                Val::Short(8)
            } else {
                Val::Shorts(vec![8; d.spp as usize])
            },
        ),
        (259, Val::Short(1)),
        (262, Val::Short(if d.spp == 1 { 1 } else { 2 })),
        (277, Val::Short(d.spp)),
        (284, Val::Short(if d.planar { 2 } else { 1 })),
        (322, Val::Short(d.tile as u16)),
        (323, Val::Short(d.tile as u16)),
        (324, Val::Longs(offsets)),
        (325, Val::Longs(counts)),
    ];
    if let Some(desc) = &d.desc {
        let mut b = desc.as_bytes().to_vec();
        b.push(0);
        entries.push((270, Val::Ascii(b)));
    }
    for (tag, text) in &d.ascii {
        let mut b = text.as_bytes().to_vec();
        b.push(0);
        entries.push((*tag, Val::Ascii(b)));
    }
    if !subs.is_empty() {
        entries.push((330, Val::Ifds(subs)));
    }
    entries.sort_by_key(|e| e.0);
    // (tag, type, count, bytes)
    let entries: Vec<(u16, u16, u32, Vec<u8>)> = entries
        .into_iter()
        .map(|(tag, v)| match v {
            Val::Short(x) => (tag, 3, 1, x.to_le_bytes().to_vec()),
            Val::Long(x) => (tag, 4, 1, x.to_le_bytes().to_vec()),
            Val::Shorts(v) => (
                tag,
                3,
                v.len() as u32,
                v.iter().flat_map(|x| x.to_le_bytes()).collect(),
            ),
            Val::Longs(v) => (
                tag,
                4,
                v.len() as u32,
                v.iter().flat_map(|x| x.to_le_bytes()).collect(),
            ),
            Val::Ascii(b) => (tag, 2, b.len() as u32, b),
            Val::Ifds(v) => (
                tag,
                13,
                v.len() as u32,
                v.iter().flat_map(|x| x.to_le_bytes()).collect(),
            ),
        })
        .collect();
    // out-of-line values first, then the directory
    let mut fields = Vec::new();
    for (_, _, _, b) in &entries {
        if b.len() > 4 {
            if f.len() % 2 == 1 {
                f.push(0);
            }
            fields.push(f.len() as u32);
            f.extend_from_slice(b);
        } else {
            fields.push(0);
        }
    }
    if f.len() % 2 == 1 {
        f.push(0);
    }
    let at = f.len() as u32;
    f.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for ((tag, typ, count, b), off) in entries.iter().zip(fields) {
        f.extend_from_slice(&tag.to_le_bytes());
        f.extend_from_slice(&typ.to_le_bytes());
        f.extend_from_slice(&count.to_le_bytes());
        if b.len() > 4 {
            f.extend_from_slice(&off.to_le_bytes());
        } else {
            let mut v = [0u8; 4];
            v[..b.len()].copy_from_slice(b);
            f.extend_from_slice(&v);
        }
    }
    f.extend_from_slice(&next.to_le_bytes());
    at
}

/// One stripped RGB directory of [`strip_tiff_bytes`].
#[derive(Clone, Copy)]
pub struct StripDir {
    pub w: u32,
    pub h: u32,
    /// `RowsPerStrip`; `None` leaves the tag out (one strip).
    pub rows: Option<u32>,
    /// `NewSubfileType`; `None` leaves the tag out.
    pub subfile: Option<u32>,
    /// Deflate (8) instead of uncompressed strips.
    pub deflate: bool,
    /// XORed into the blue sample, to tell directories apart.
    pub mark: u8,
}

impl StripDir {
    pub fn new(w: u32, h: u32) -> StripDir {
        StripDir {
            w,
            h,
            rows: None,
            subfile: None,
            deflate: false,
            mark: 0,
        }
    }
}

/// The expected pixel of a [`StripDir`] at (x, y).
pub fn strip_pixel(d: &StripDir, x: i64, y: i64) -> [u8; 3] {
    [x as u8, y as u8, (x ^ y) as u8 ^ d.mark]
}

/// Classic TIFF of stripped RGB directories, chained in order.
pub fn strip_tiff_bytes(dirs: &[StripDir]) -> Vec<u8> {
    let mut f: Vec<u8> = b"II*\0\0\0\0\0".to_vec();
    let mut link = 4usize;
    for d in dirs {
        let rows = d.rows.unwrap_or(d.h).min(d.h);
        let mut offsets = Vec::new();
        let mut counts = Vec::new();
        for y0 in (0..d.h).step_by(rows as usize) {
            let mut raw = Vec::new();
            for y in y0..(y0 + rows).min(d.h) {
                for x in 0..d.w {
                    raw.extend_from_slice(&strip_pixel(d, i64::from(x), i64::from(y)));
                }
            }
            if d.deflate {
                let mut z = ZlibEncoder::new(Vec::new(), Default::default());
                z.write_all(&raw).unwrap();
                raw = z.finish().unwrap();
            }
            offsets.push(f.len() as u32);
            counts.push(raw.len() as u32);
            f.extend_from_slice(&raw);
        }
        let n = offsets.len() as u32;
        let mut entries: Vec<(u16, u16, u32, u32)> = Vec::new();
        if let Some(t) = d.subfile {
            entries.push((254, 4, 1, t));
        }
        entries.extend([
            (256, 4, 1, d.w),
            (257, 4, 1, d.h),
            (258, 3, 1, 8),
            (259, 3, 1, if d.deflate { 8 } else { 1 }),
            (262, 3, 1, 2),
            (273, 4, n, 0),
            (277, 3, 1, 3),
        ]);
        if let Some(r) = d.rows {
            entries.push((278, 4, 1, r));
        }
        entries.extend([(279, 4, n, 0), (284, 3, 1, 1)]);
        let ifd_at = f.len() as u32;
        f[link..link + 4].copy_from_slice(&ifd_at.to_le_bytes());
        let arrays_at = ifd_at + 2 + 12 * entries.len() as u32 + 4;
        f.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, typ, count, v) in &entries {
            let v = match (*tag, n) {
                (273, 1) => offsets[0],
                (279, 1) => counts[0],
                (273, _) => arrays_at,
                (279, _) => arrays_at + 4 * n,
                _ => *v,
            };
            f.extend_from_slice(&tag.to_le_bytes());
            f.extend_from_slice(&typ.to_le_bytes());
            f.extend_from_slice(&count.to_le_bytes());
            f.extend_from_slice(&v.to_le_bytes());
        }
        link = f.len();
        f.extend_from_slice(&0u32.to_le_bytes());
        if n > 1 {
            for v in offsets.iter().chain(&counts) {
                f.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    f
}

/// Sample `k` of pixel (x, y) in [`tiff16_bytes`]: spread over the 16-bit range.
pub fn sample16(x: u32, y: u32, k: u32) -> u16 {
    ((x * 40503 + y * 9973 + k * 21841) % 65536) as u16
}

/// Tiled, uncompressed classic TIFF of `w`x`h` with `t`x`t` tiles of 16-bit samples
/// ([`sample16`]), `spp` per pixel, in either byte order.
pub fn tiff16_bytes(
    w: u32,
    h: u32,
    t: u32,
    spp: u16,
    photometric: u16,
    big_endian: bool,
) -> Vec<u8> {
    let (u16b, u32b) = if big_endian {
        (
            u16::to_be_bytes as fn(u16) -> [u8; 2],
            u32::to_be_bytes as fn(u32) -> [u8; 4],
        )
    } else {
        (
            u16::to_le_bytes as fn(u16) -> [u8; 2],
            u32::to_le_bytes as fn(u32) -> [u8; 4],
        )
    };
    let (tx, ty) = (w.div_ceil(t), h.div_ceil(t));
    let n = tx * ty;
    let tile_bytes = t * t * u32::from(spp) * 2;
    let mut data = Vec::new();
    for r in 0..ty {
        for c in 0..tx {
            for y in 0..t {
                for x in 0..t {
                    for k in 0..u32::from(spp) {
                        data.extend_from_slice(&u16b(sample16(c * t + x, r * t + y, k)));
                    }
                }
            }
        }
    }
    let ifd_at = 8 + data.len() as u32;
    let entries: Vec<(u16, u16, u32)> = vec![
        (256, 4, w),
        (257, 4, h),
        (258, 3, 16),
        (259, 3, 1),
        (262, 3, u32::from(photometric)),
        (277, 3, u32::from(spp)),
        (284, 3, 1),
        (322, 3, t),
        (323, 3, t),
        (324, 4, 0),
        (325, 4, 0),
    ];
    let arrays_at = ifd_at + 2 + 12 * entries.len() as u32 + 4;
    let mut f: Vec<u8> = Vec::new();
    f.extend_from_slice(if big_endian { b"MM\0*" } else { b"II*\0" });
    f.extend_from_slice(&u32b(ifd_at));
    f.extend_from_slice(&data);
    f.extend_from_slice(&u16b(entries.len() as u16));
    for (tag, typ, v) in entries {
        let count = if matches!(tag, 324 | 325) { n } else { 1 };
        f.extend_from_slice(&u16b(tag));
        f.extend_from_slice(&u16b(typ));
        f.extend_from_slice(&u32b(count));
        match (tag, n) {
            (324, 1) => f.extend_from_slice(&u32b(8)),
            (325, 1) => f.extend_from_slice(&u32b(tile_bytes)),
            (324, _) => f.extend_from_slice(&u32b(arrays_at)),
            (325, _) => f.extend_from_slice(&u32b(arrays_at + 4 * n)),
            // a SHORT sits in the first 2 bytes of the value field
            _ if typ == 3 => f.extend_from_slice(&[&u16b(v as u16)[..], &[0, 0]].concat()),
            _ => f.extend_from_slice(&u32b(v)),
        }
    }
    f.extend_from_slice(&u32b(0));
    for i in 0..n {
        f.extend_from_slice(&u32b(8 + i * tile_bytes));
    }
    for _ in 0..n {
        f.extend_from_slice(&u32b(tile_bytes));
    }
    f
}

/// A 64 x 64 tiled TIFF whose description is `len` bytes of text, in `dir`: past the tag limit
/// when `len` is over `Limits::tag_bytes` (the length counts the NUL).
pub fn big_description_tiff(dir: &TempDir, len: usize) -> PathBuf {
    let desc = "d".repeat(len - 1);
    let p = dir.0.join("described.tif");
    let f = tiled_tiff_strings(64, 64, 64, &[(270, &desc)], |_, _| vec![128; 64 * 64 * 3]);
    std::fs::write(&p, f).unwrap();
    p
}

/// Writes [`tiff_bytes`] to a fresh file under the temporary directory.
pub fn write_tiff(name: &str, w: u32, h: u32, t: u32) -> (PathBuf, TempDir) {
    let dir = TempDir::new(name);
    let p = dir.0.join("grid.tif");
    std::fs::write(&p, tiff_bytes(w, h, t)).unwrap();
    (p, dir)
}

/// The expected pixel of [`tiff_bytes`] at (x, y).
pub fn pixel(x: i64, y: i64) -> [u8; 3] {
    [x as u8, y as u8, (x ^ y) as u8]
}

/// A symbolic link at `link` to the file `target`: `false` (after a line saying the test is
/// skipped) when the system refuses to make one, as Windows does without the privilege to
/// create links (error 1314) or developer mode. Any other failure panics.
pub fn symlink_file(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_file(target, link);
    #[cfg(not(any(unix, windows)))]
    let made: std::io::Result<()> = Err(std::io::ErrorKind::Unsupported.into());
    match made {
        Ok(()) => true,
        Err(e)
            if e.kind() == std::io::ErrorKind::PermissionDenied
                || e.kind() == std::io::ErrorKind::Unsupported
                || (cfg!(windows) && e.raw_os_error() == Some(1314)) =>
        {
            println!("skipped: no symbolic link can be made here ({e})");
            false
        }
        Err(e) => panic!("symlink {} -> {}: {e}", link.display(), target.display()),
    }
}

/// One subblock of [`czi_bytes`]: pixel type (3 BGR24, 4 BGR48), compression (0 none, 5 zstd
/// v0, 6 zstd v1), level-0 position, stored size, downsample, scene, mosaic index, and its data
/// as stored.
pub struct CziBlock {
    pub pixel_type: i32,
    pub compression: i32,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub ds: u32,
    pub scene: Option<i32>,
    pub m: Option<i32>,
    pub data: Vec<u8>,
}

/// A segment: 16-byte identifier, allocated and used size, data.
fn czi_segment(id: &str, data: &[u8]) -> Vec<u8> {
    let mut s = vec![0u8; 32];
    s[..id.len()].copy_from_slice(id.as_bytes());
    s[16..24].copy_from_slice(&(data.len() as u64).to_le_bytes());
    s[24..32].copy_from_slice(&(data.len() as u64).to_le_bytes());
    s.extend_from_slice(data);
    s
}

/// A DV directory entry of `b` whose segment is at `pos`.
fn czi_entry(b: &CziBlock, pos: u64) -> Vec<u8> {
    let mut dims: Vec<(&str, i32, i32, i32)> = vec![
        ("X", b.x, (b.w * b.ds) as i32, b.w as i32),
        ("Y", b.y, (b.h * b.ds) as i32, b.h as i32),
        ("C", 0, 1, 1),
    ];
    if let Some(s) = b.scene {
        dims.push(("S", s, 1, 1));
    }
    if let Some(m) = b.m {
        dims.push(("M", m, 1, 1));
    }
    let mut e = vec![0u8; 32];
    e[..2].copy_from_slice(b"DV");
    e[2..6].copy_from_slice(&b.pixel_type.to_le_bytes());
    e[6..14].copy_from_slice(&pos.to_le_bytes());
    e[18..22].copy_from_slice(&b.compression.to_le_bytes());
    e[28..32].copy_from_slice(&(dims.len() as i32).to_le_bytes());
    for (n, start, size, stored) in dims {
        let mut d = vec![0u8; 20];
        d[..1].copy_from_slice(n.as_bytes());
        d[4..8].copy_from_slice(&start.to_le_bytes());
        d[8..12].copy_from_slice(&size.to_le_bytes());
        d[16..20].copy_from_slice(&stored.to_le_bytes());
        e.extend_from_slice(&d);
    }
    e
}

/// A CZI file: the file header, the subblocks (each with a short metadata XML), the metadata
/// segment holding `xml`, the attachments (name, file type, data) and the two directories.
pub fn czi_bytes(blocks: &[CziBlock], xml: &str, attachments: &[(&str, &str, Vec<u8>)]) -> Vec<u8> {
    let mut f = vec![0u8; 544];
    let mut entries = Vec::new();
    for b in blocks {
        let pos = f.len() as u64;
        let e = czi_entry(b, pos);
        let meta = b"<METADATA/>";
        let mut d = vec![0u8; 16];
        d[..4].copy_from_slice(&(meta.len() as i32).to_le_bytes());
        d[8..16].copy_from_slice(&(b.data.len() as u64).to_le_bytes());
        d.extend_from_slice(&e);
        d.resize(256.max(d.len()), 0);
        d.extend_from_slice(meta);
        d.extend_from_slice(&b.data);
        f.extend_from_slice(&czi_segment("ZISRAWSUBBLOCK", &d));
        entries.extend_from_slice(&e);
    }
    let meta_pos = f.len() as u64;
    let mut d = vec![0u8; 256];
    d[..4].copy_from_slice(&(xml.len() as i32).to_le_bytes());
    d.extend_from_slice(xml.as_bytes());
    f.extend_from_slice(&czi_segment("ZISRAWMETADATA", &d));
    let mut att_entries = Vec::new();
    for (name, kind, data) in attachments {
        let pos = f.len() as u64;
        let mut e = vec![0u8; 128];
        e[..2].copy_from_slice(b"A1");
        e[12..20].copy_from_slice(&pos.to_le_bytes());
        e[40..40 + kind.len()].copy_from_slice(kind.as_bytes());
        e[48..48 + name.len()].copy_from_slice(name.as_bytes());
        let mut d = vec![0u8; 256];
        d[..4].copy_from_slice(&(data.len() as i32).to_le_bytes());
        d[16..144].copy_from_slice(&e);
        d.extend_from_slice(data);
        f.extend_from_slice(&czi_segment("ZISRAWATTACH", &d));
        att_entries.extend_from_slice(&e);
    }
    let dir_pos = f.len() as u64;
    let mut d = vec![0u8; 128];
    d[..4].copy_from_slice(&(blocks.len() as i32).to_le_bytes());
    d.extend_from_slice(&entries);
    f.extend_from_slice(&czi_segment("ZISRAWDIRECTORY", &d));
    let att_pos = f.len() as u64;
    let mut d = vec![0u8; 256];
    d[..4].copy_from_slice(&(attachments.len() as i32).to_le_bytes());
    d.extend_from_slice(&att_entries);
    f.extend_from_slice(&czi_segment("ZISRAWATTDIR", &d));
    let mut h = vec![0u8; 512];
    h[..4].copy_from_slice(&1i32.to_le_bytes());
    h[52..60].copy_from_slice(&dir_pos.to_le_bytes());
    h[60..68].copy_from_slice(&meta_pos.to_le_bytes());
    h[72..80].copy_from_slice(&att_pos.to_le_bytes());
    let head = czi_segment("ZISRAWFILE", &h);
    f[..head.len()].copy_from_slice(&head);
    f
}

/// Metadata of a `w` x `h` CZI of `scenes` scenes and 0.25 µm pixels (`None`: no `SizeS`).
pub fn czi_xml(w: u32, h: u32, scenes: Option<u32>) -> String {
    let s = scenes.map_or(String::new(), |s| format!("<SizeS>{s}</SizeS>"));
    format!(
        "<ImageDocument><Metadata><Information><Image><SizeX>{w}</SizeX><SizeY>{h}</SizeY>{s}\
         </Image></Information><Scaling><Items><Distance Id=\"X\"><Value>2.5E-07</Value>\
         </Distance><Distance Id=\"Y\"><Value>2.5E-07</Value></Distance></Items></Scaling>\
         </Metadata></ImageDocument>"
    )
}

/// A directory removed when dropped.
pub struct TempDir(pub PathBuf);

impl TempDir {
    /// A new directory under the system's temporary directory: its own even when two tests
    /// running at once ask for the same name, since a directory that already exists is never
    /// taken.
    pub fn new(name: &str) -> TempDir {
        let base = std::env::temp_dir();
        for n in 0u32.. {
            let d = base.join(format!("lamelle-test-{name}-{}-{n}", std::process::id()));
            match std::fs::create_dir(&d) {
                Ok(()) => return TempDir(d),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("{}: {e}", d.display()),
            }
        }
        unreachable!("one of 2^32 names is free")
    }
}

impl Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `LAMELLE_TEST_DATA` (default the repository's `tests/data`, `make pull-slides`) joined with `rel`, when it exists.
pub fn data(rel: &str) -> Option<PathBuf> {
    let base = std::env::var_os("LAMELLE_TEST_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/data")));
    let p = base.join(rel);
    p.exists().then_some(p)
}

/// The real slide `rel` under `LAMELLE_TEST_DATA`: a test that asked for it fails when it is absent,
/// it is never skipped. Those tests are `#[ignore = "real slides: LAMELLE_TEST_DATA"]`, run by
/// `cargo nextest run --run-ignored all` (`make test-slides`, the CI slides job).
pub fn slide(rel: &str) -> PathBuf {
    data(rel).unwrap_or_else(|| {
        panic!("{rel} not found under LAMELLE_TEST_DATA (make pull-slides, then --run-ignored all)")
    })
}

/// FNV-1a of a buffer: compact equality of large pixel buffers in assertion messages.
pub fn hash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf29ce484222325u64, |h, &v| {
        (h ^ u64::from(v)).wrapping_mul(0x100000001b3)
    })
}

/// NGR image bytes as OpenSlide reads them: a 32-byte header (`GN`, width, height, column width,
/// data offset 32), then `width / column_width` columns (rounded up), each `height` rows of
/// `column_width` pixels of three little-endian u16 samples `sample(x, y, channel)`.
pub fn ngr_bytes(w: u32, h: u32, cw: u32, sample: impl Fn(u32, u32, usize) -> u16) -> Vec<u8> {
    let mut b = b"GN\0\0".to_vec();
    for v in [w, h, cw] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&[0; 8]);
    b.extend_from_slice(&32u32.to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    for col in 0..w.div_ceil(cw) {
        for y in 0..h {
            for x in col * cw..(col + 1) * cw {
                for c in 0..3 {
                    b.extend_from_slice(&sample(x, y, c).to_le_bytes());
                }
            }
        }
    }
    b
}

/// A 16-bit sample using all 16 bits (bits above 11 too, which the 8-bit conversion drops).
pub fn ngr_sample(x: u32, y: u32, c: usize) -> u16 {
    let v = (x.wrapping_mul(7919) ^ y.wrapping_mul(104_729) ^ (c as u32).wrapping_mul(1_299_709))
        .wrapping_mul(2_654_435_761);
    (v >> 16) as u16
}

/// The 8-bit pixel OpenSlide makes of [`ngr_sample`]s: bits 4 to 11.
pub fn ngr_pixel(x: u32, y: u32) -> [u8; 3] {
    [0, 1, 2].map(|c| (ngr_sample(x, y, c) >> 4) as u8)
}

/// A VMU key file (CRLF, as Hamamatsu writes) naming `image` and `map`, with `extra` keys.
pub fn vmu_key(image: &str, map: &str, extra: &[(&str, &str)]) -> String {
    let mut s = String::from("[Uncompressed Virtual Microscope Specimen]\r\nNoLayers=1\r\n");
    for (k, v) in [
        ("ImageFile", image),
        ("MapFile", map),
        ("BitsPerPixel", "36"),
        ("PixelOrder", "RGB"),
    ]
    .iter()
    .chain(extra)
    {
        s.push_str(&format!("{k}={v}\r\n"));
    }
    s
}

/// A 24 x 16 baseline JPEG (4:4:4), the macro image of synthetic VMS / VMU slides.
pub const MACRO_JPEG: &[u8] = include_bytes!("../data/macro-24x16.jpg");

/// [`MACRO_JPEG`] after APP5 segments of `total` bytes or more: a header that long.
pub fn macro_after_app(total: usize) -> Vec<u8> {
    let mut j = vec![0xff, 0xd8];
    let mut put = 0;
    while put < total {
        let seg = (total - put).clamp(4, 0xffff + 2);
        let len = u16::try_from(seg - 2).unwrap();
        j.extend_from_slice(&[0xff, 0xe5]);
        j.extend_from_slice(&len.to_be_bytes());
        j.extend(std::iter::repeat_n(0x11u8, seg - 4));
        put += seg;
    }
    j.extend_from_slice(&MACRO_JPEG[2..]);
    j
}

#[cfg(test)]
mod tests {
    use super::TempDir;

    /// Two directories asked under one name are two directories, each removed when dropped.
    #[test]
    fn temp_dirs_of_one_name_are_distinct() {
        let (a, b) = (TempDir::new("same"), TempDir::new("same"));
        assert_ne!(a.0, b.0);
        assert!(a.0.is_dir() && b.0.is_dir());
        let (pa, pb) = (a.0.clone(), b.0.clone());
        drop((a, b));
        assert!(!pa.exists() && !pb.exists());
    }
}
