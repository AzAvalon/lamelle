//! DICOM WSI files written byte by byte: a one-file instance of a few frames, uncompressed or
//! RLE Lossless, every pixel known.

pub const WSI: &str = "1.2.840.10008.5.1.4.1.1.77.1.6";
pub const EXPLICIT: &str = "1.2.840.10008.1.2.1";
pub const IMPLICIT: &str = "1.2.840.10008.1.2";
pub const RLE: &str = "1.2.840.10008.1.2.5";
pub const UNDEFINED: u32 = 0xffff_ffff;
pub const BG: [u8; 3] = [255, 255, 255];

pub const fn t(g: u16, e: u16) -> u32 {
    (g as u32) << 16 | e as u32
}

/// A value: bytes of a VR, or an undefined-length sequence of items.
#[derive(Clone)]
pub enum V {
    B([u8; 2], Vec<u8>),
    Seq(Vec<Vec<(u32, V)>>),
}

pub fn long_vr(vr: [u8; 2]) -> bool {
    matches!(&vr, b"OB" | b"OW" | b"SQ" | b"UN" | b"UT" | b"OV")
}

/// One element, explicit or implicit VR little endian; values padded to an even length.
pub fn put(out: &mut Vec<u8>, implicit: bool, tag: u32, v: &V) {
    out.extend_from_slice(&((tag >> 16) as u16).to_le_bytes());
    out.extend_from_slice(&(tag as u16).to_le_bytes());
    match v {
        V::B(vr, val) => {
            let mut val = val.clone();
            if val.len() % 2 == 1 {
                val.push(if vr == b"UI" || vr == b"OB" { 0 } else { b' ' });
            }
            if implicit {
                out.extend_from_slice(&(val.len() as u32).to_le_bytes());
            } else {
                out.extend_from_slice(vr);
                if long_vr(*vr) {
                    out.extend_from_slice(&[0, 0]);
                    out.extend_from_slice(&(val.len() as u32).to_le_bytes());
                } else {
                    out.extend_from_slice(&(val.len() as u16).to_le_bytes());
                }
            }
            out.extend_from_slice(&val);
        }
        V::Seq(items) => {
            if !implicit {
                out.extend_from_slice(b"SQ\0\0");
            }
            out.extend_from_slice(&UNDEFINED.to_le_bytes());
            for item in items {
                out.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0]);
                out.extend_from_slice(&UNDEFINED.to_le_bytes());
                for (tag, v) in item {
                    put(out, implicit, *tag, v);
                }
                out.extend_from_slice(&[0xfe, 0xff, 0x0d, 0xe0, 0, 0, 0, 0]);
            }
            out.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
        }
    }
}

pub fn s(vr: &[u8; 2], v: &str) -> V {
    V::B(*vr, v.as_bytes().to_vec())
}

pub fn us(v: u16) -> V {
    V::B(*b"US", v.to_le_bytes().to_vec())
}

pub fn ul(v: u32) -> V {
    V::B(*b"UL", v.to_le_bytes().to_vec())
}

pub fn sl(v: i32) -> V {
    V::B(*b"SL", v.to_le_bytes().to_vec())
}

/// Pixel (x, y) of frame `f`: every frame and every position its own colour.
pub fn px(f: usize, x: u32, y: u32) -> [u8; 3] {
    [(f * 50 + 10) as u8, (x * 20 + 3) as u8, (y * 20 + 5) as u8]
}

/// Frame `f`, `w` x `h`, as interleaved RGB.
pub fn frame_rgb(f: usize, w: u32, h: u32) -> Vec<u8> {
    (0..h)
        .flat_map(|y| (0..w).flat_map(move |x| px(f, x, y)))
        .collect()
}

/// PackBits literal runs of at most 128 bytes.
pub fn literal(p: &[u8]) -> Vec<u8> {
    p.chunks(128)
        .flat_map(|c| std::iter::once((c.len() - 1) as u8).chain(c.iter().copied()))
        .collect()
}

/// An RLE Lossless frame: a header of three segments, one PackBits plane each.
pub fn rle_frame(rgb: &[u8]) -> Vec<u8> {
    let mut f = vec![0u8; 64];
    f[..4].copy_from_slice(&3u32.to_le_bytes());
    for c in 0..3 {
        let at = f.len() as u32;
        f[4 + 4 * c..8 + 4 * c].copy_from_slice(&at.to_le_bytes());
        let plane: Vec<u8> = rgb.iter().skip(c).step_by(3).copied().collect();
        f.extend(literal(&plane));
    }
    if f.len() % 2 == 1 {
        f.push(0);
    }
    f
}

/// How the Basic Offset Table of encapsulated pixel data is written.
#[derive(Clone)]
pub enum Bot {
    Empty,
    /// The right offsets.
    Right,
    /// These offsets (bytes after the table).
    Given(Vec<u32>),
}

/// A one-file DICOM WSI instance: `frames` tiles of `tile` pixels in a `total` matrix.
#[derive(Clone)]
pub struct Dcm {
    pub ts: &'static str,
    pub flavor: &'static str,
    pub sop: String,
    pub series: &'static str,
    pub tile: (u32, u32),
    pub total: (u32, u32),
    /// Frame `i` is `frame_rgb(first + i)`.
    pub frames: usize,
    pub first: usize,
    /// NumberOfFrames as written; the frame count when `None`.
    pub declared: Option<String>,
    /// TILED_SPARSE: per-frame (column, row) positions, 1-based level pixels.
    pub positions: Option<Vec<(i32, i32)>>,
    pub bot: Bot,
    /// Elements added to the dataset (sorted with the others).
    pub extra: Vec<(u32, V)>,
    /// Native pixel data: the declared length, when not the frames' length.
    pub native_len: Option<u32>,
    /// Bytes after the pixel data.
    pub trailing: Vec<u8>,
}

impl Dcm {
    pub fn new(ts: &'static str) -> Dcm {
        Dcm {
            ts,
            flavor: "VOLUME",
            sop: "1.2.3.4.5.1".into(),
            series: "1.2.3.4.5",
            tile: (4, 4),
            total: (8, 8),
            frames: 4,
            first: 0,
            declared: None,
            positions: None,
            bot: Bot::Empty,
            extra: Vec::new(),
            native_len: None,
            trailing: Vec::new(),
        }
    }

    pub fn implicit(&self) -> bool {
        self.ts == IMPLICIT
    }

    pub fn encoded_frames(&self) -> Vec<Vec<u8>> {
        (0..self.frames)
            .map(|i| {
                let rgb = frame_rgb(self.first + i, self.tile.0, self.tile.1);
                if self.ts == RLE { rle_frame(&rgb) } else { rgb }
            })
            .collect()
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut f = vec![0u8; 128];
        f.extend_from_slice(b"DICM");
        for (tag, v) in [
            (t(2, 1), V::B(*b"OB", vec![0, 1])),
            (t(2, 2), s(b"UI", WSI)),
            (t(2, 3), s(b"UI", &self.sop)),
            (t(2, 0x10), s(b"UI", self.ts)),
        ] {
            put(&mut f, false, tag, &v);
        }
        let declared = self
            .declared
            .clone()
            .unwrap_or_else(|| self.frames.to_string());
        let mut elems: Vec<(u32, V)> = vec![
            (
                t(8, 8),
                s(b"CS", &format!("ORIGINAL\\PRIMARY\\{}\\NONE", self.flavor)),
            ),
            (t(8, 0x16), s(b"UI", WSI)),
            (t(8, 0x18), s(b"UI", &self.sop)),
            (t(0x20, 0xd), s(b"UI", "1.2.3")),
            (t(0x20, 0xe), s(b"UI", self.series)),
            (
                t(0x20, 0x9311),
                s(
                    b"CS",
                    if self.positions.is_some() {
                        "TILED_SPARSE"
                    } else {
                        "TILED_FULL"
                    },
                ),
            ),
            (t(0x28, 2), us(3)),
            (t(0x28, 4), s(b"CS", "RGB")),
            (t(0x28, 6), us(0)),
            (t(0x28, 8), s(b"IS", &declared)),
            (t(0x28, 0x10), us(self.tile.1 as u16)),
            (t(0x28, 0x11), us(self.tile.0 as u16)),
            (t(0x28, 0x100), us(8)),
            (t(0x28, 0x101), us(8)),
            (t(0x28, 0x103), us(0)),
            (t(0x48, 6), ul(self.total.0)),
            (t(0x48, 7), ul(self.total.1)),
        ];
        if let Some(pos) = &self.positions {
            let items = pos
                .iter()
                .map(|&(c, r)| {
                    vec![(
                        t(0x48, 0x21a),
                        V::Seq(vec![vec![(t(0x48, 0x21e), sl(c)), (t(0x48, 0x21f), sl(r))]]),
                    )]
                })
                .collect();
            elems.push((t(0x5200, 0x9230), V::Seq(items)));
        }
        elems.extend(self.extra.iter().cloned());
        elems.sort_by_key(|e| e.0);
        for (tag, v) in &elems {
            put(&mut f, self.implicit(), *tag, v);
        }
        let frames = self.encoded_frames();
        f.extend_from_slice(&[0xe0, 0x7f, 0x10, 0x00]);
        if self.ts == RLE {
            if !self.implicit() {
                f.extend_from_slice(b"OB\0\0");
            }
            f.extend_from_slice(&UNDEFINED.to_le_bytes());
            let offsets: Vec<u32> = match &self.bot {
                Bot::Empty => Vec::new(),
                Bot::Given(o) => o.clone(),
                Bot::Right => frames
                    .iter()
                    .scan(0u32, |at, fr| {
                        let o = *at;
                        *at += 8 + fr.len() as u32;
                        Some(o)
                    })
                    .collect(),
            };
            f.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0]);
            f.extend_from_slice(&(4 * offsets.len() as u32).to_le_bytes());
            for o in offsets {
                f.extend_from_slice(&o.to_le_bytes());
            }
            for fr in &frames {
                f.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0]);
                f.extend_from_slice(&(fr.len() as u32).to_le_bytes());
                f.extend_from_slice(fr);
            }
            f.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
        } else {
            let data = frames.concat();
            if !self.implicit() {
                f.extend_from_slice(b"OB\0\0");
            }
            let len = self.native_len.unwrap_or(data.len() as u32);
            f.extend_from_slice(&len.to_le_bytes());
            f.extend_from_slice(&data[..(len as usize).min(data.len())]);
        }
        f.extend_from_slice(&self.trailing);
        f
    }
}
