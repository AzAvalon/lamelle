//! TIFF files written byte by byte: classic or BigTIFF, either byte order, any entry (type,
//! count, value or raw offset), directories chained in any order (loops too), and NDPI's 64-bit
//! dialect.

use std::path::PathBuf;

use crate::slides::TempDir;

/// TIFF field types.
pub const BYTE: u16 = 1;
pub const ASCII: u16 = 2;
pub const SHORT: u16 = 3;
pub const LONG: u16 = 4;
pub const RATIONAL: u16 = 5;
pub const FLOAT: u16 = 11;
pub const DOUBLE: u16 = 12;
pub const IFD: u16 = 13;
pub const LONG8: u16 = 16;

/// The value of an entry.
#[derive(Clone, Debug)]
pub enum Val {
    /// The value's bytes (in the file's byte order): in the entry when they fit, else written
    /// before the directory and pointed to.
    Bytes(Vec<u8>),
    /// The raw value field: an offset (or an inline value) whatever the type and count say.
    At(u64),
}

/// One directory entry.
#[derive(Clone, Debug)]
pub struct Ent {
    pub tag: u16,
    pub typ: u16,
    pub count: u64,
    pub val: Val,
}

/// A TIFF being written: values and tiles appended as they come, directories after their
/// values.
pub struct W {
    pub buf: Vec<u8>,
    pub be: bool,
    pub big: bool,
    /// (directory offset, position of its next-directory field)
    links: Vec<(u64, usize)>,
}

impl W {
    pub fn new(be: bool, big: bool) -> W {
        let mut w = W {
            buf: Vec::new(),
            be,
            big,
            links: Vec::new(),
        };
        w.buf.extend_from_slice(if be { b"MM" } else { b"II" });
        let magic = if big { 43 } else { 42 };
        w.buf.extend_from_slice(&w.u16b(magic));
        if big {
            w.buf.extend_from_slice(&w.u16b(8));
            w.buf.extend_from_slice(&w.u16b(0));
            w.buf.extend_from_slice(&[0; 8]);
        } else {
            w.buf.extend_from_slice(&[0; 4]);
        }
        w
    }

    pub fn classic() -> W {
        W::new(false, false)
    }

    pub fn u16b(&self, v: u16) -> [u8; 2] {
        if self.be {
            v.to_be_bytes()
        } else {
            v.to_le_bytes()
        }
    }

    pub fn u32b(&self, v: u32) -> [u8; 4] {
        if self.be {
            v.to_be_bytes()
        } else {
            v.to_le_bytes()
        }
    }

    pub fn u64b(&self, v: u64) -> [u8; 8] {
        if self.be {
            v.to_be_bytes()
        } else {
            v.to_le_bytes()
        }
    }

    /// An offset field (4 or 8 bytes).
    fn off(&self, v: u64) -> Vec<u8> {
        if self.big {
            self.u64b(v).to_vec()
        } else {
            self.u32b(u32::try_from(v).expect("classic offset"))
                .to_vec()
        }
    }

    /// Appends `b` (at an even offset) and returns where it starts.
    pub fn blob(&mut self, b: &[u8]) -> u64 {
        if self.buf.len() % 2 == 1 {
            self.buf.push(0);
        }
        let at = self.buf.len() as u64;
        self.buf.extend_from_slice(b);
        at
    }

    pub fn short(&self, tag: u16, v: u16) -> Ent {
        self.shorts(tag, &[v])
    }

    pub fn long(&self, tag: u16, v: u32) -> Ent {
        self.longs(tag, &[v])
    }

    pub fn shorts(&self, tag: u16, v: &[u16]) -> Ent {
        Ent {
            tag,
            typ: SHORT,
            count: v.len() as u64,
            val: Val::Bytes(v.iter().flat_map(|&x| self.u16b(x)).collect()),
        }
    }

    pub fn longs(&self, tag: u16, v: &[u32]) -> Ent {
        Ent {
            tag,
            typ: LONG,
            count: v.len() as u64,
            val: Val::Bytes(v.iter().flat_map(|&x| self.u32b(x)).collect()),
        }
    }

    pub fn long8s(&self, tag: u16, v: &[u64]) -> Ent {
        Ent {
            tag,
            typ: LONG8,
            count: v.len() as u64,
            val: Val::Bytes(v.iter().flat_map(|&x| self.u64b(x)).collect()),
        }
    }

    /// Offsets: LONG8 in a BigTIFF, LONG in a classic one.
    pub fn offsets(&self, tag: u16, v: &[u64]) -> Ent {
        if self.big {
            self.long8s(tag, v)
        } else {
            let v: Vec<u32> = v.iter().map(|&x| x as u32).collect();
            self.longs(tag, &v)
        }
    }

    pub fn ascii(&self, tag: u16, s: &str) -> Ent {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        Ent {
            tag,
            typ: ASCII,
            count: b.len() as u64,
            val: Val::Bytes(b),
        }
    }

    pub fn rational(&self, tag: u16, num: u32, den: u32) -> Ent {
        let mut b = self.u32b(num).to_vec();
        b.extend_from_slice(&self.u32b(den));
        Ent {
            tag,
            typ: RATIONAL,
            count: 1,
            val: Val::Bytes(b),
        }
    }

    pub fn double(&self, tag: u16, v: f64) -> Ent {
        Ent {
            tag,
            typ: DOUBLE,
            count: 1,
            val: Val::Bytes(self.u64b(v.to_bits()).to_vec()),
        }
    }

    /// An entry of any type and count whose value field holds `at`.
    pub fn raw(tag: u16, typ: u16, count: u64, at: u64) -> Ent {
        Ent {
            tag,
            typ,
            count,
            val: Val::At(at),
        }
    }

    /// Writes a directory of `entries` (sorted by tag here), its next pointer 0; returns its
    /// offset.
    pub fn ifd(&mut self, entries: &[Ent]) -> u64 {
        let mut entries = entries.to_vec();
        entries.sort_by_key(|e| e.tag);
        let inline = if self.big { 8 } else { 4 };
        let mut fields = Vec::new();
        for e in &entries {
            fields.push(match &e.val {
                Val::Bytes(b) if b.len() <= inline => {
                    let mut v = b.clone();
                    v.resize(inline, 0);
                    v
                }
                Val::Bytes(b) => {
                    let at = self.blob(&b.clone());
                    self.off(at)
                }
                Val::At(a) => self.off(*a),
            });
        }
        let at = self.blob(&[]);
        let n = entries.len() as u64;
        if self.big {
            self.buf.extend_from_slice(&self.u64b(n));
        } else {
            self.buf.extend_from_slice(&self.u16b(n as u16));
        }
        for (e, f) in entries.iter().zip(fields) {
            self.buf.extend_from_slice(&self.u16b(e.tag));
            self.buf.extend_from_slice(&self.u16b(e.typ));
            if self.big {
                self.buf.extend_from_slice(&self.u64b(e.count));
            } else {
                self.buf.extend_from_slice(&self.u32b(e.count as u32));
            }
            self.buf.extend_from_slice(&f);
        }
        self.links.push((at, self.buf.len()));
        let zero = self.off(0);
        self.buf.extend_from_slice(&zero);
        at
    }

    /// Points the header at directory `at`.
    pub fn set_first(&mut self, at: u64) {
        let f = self.off(at);
        let pos = if self.big { 8 } else { 4 };
        self.buf[pos..pos + f.len()].copy_from_slice(&f);
    }

    /// Sets the next pointer of directory `dir` (written by [`W::ifd`]).
    pub fn set_next(&mut self, dir: u64, next: u64) {
        let pos = self
            .links
            .iter()
            .find(|l| l.0 == dir)
            .expect("a directory")
            .1;
        let f = self.off(next);
        self.buf[pos..pos + f.len()].copy_from_slice(&f);
    }

    /// The header points at `dirs[0]`, each directory at the next.
    pub fn chain(&mut self, dirs: &[u64]) {
        self.set_first(dirs[0]);
        for p in dirs.windows(2) {
            self.set_next(p[0], p[1]);
        }
    }

    /// The tiles of a `w`x`h` uncompressed 8-bit RGB image of `t`x`t` tiles, pixel (x, y) =
    /// `px(x, y)`, appended; returns the entries of its directory (tile tables included).
    pub fn rgb_tiled(
        &mut self,
        w: u32,
        h: u32,
        t: u32,
        px: impl Fn(u32, u32) -> [u8; 3],
    ) -> Vec<Ent> {
        let (tx, ty) = (w.div_ceil(t), h.div_ceil(t));
        let (mut offs, mut counts) = (Vec::new(), Vec::new());
        for r in 0..ty {
            for c in 0..tx {
                let mut d = Vec::with_capacity((t * t * 3) as usize);
                for y in 0..t {
                    for x in 0..t {
                        d.extend_from_slice(&px(c * t + x, r * t + y));
                    }
                }
                offs.push(self.blob(&d));
                counts.push(d.len() as u64);
            }
        }
        let mut e = self.rgb_tags(w, h);
        e.extend([
            self.long(322, t),
            self.long(323, t),
            self.offsets(324, &offs),
            self.offsets(325, &counts),
        ]);
        e
    }

    /// Size, 8-bit RGB uncompressed, interleaved.
    pub fn rgb_tags(&self, w: u32, h: u32) -> Vec<Ent> {
        vec![
            self.long(256, w),
            self.long(257, h),
            self.shorts(258, &[8, 8, 8]),
            self.short(259, 1),
            self.short(262, 2),
            self.short(277, 3),
            self.short(284, 1),
        ]
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

/// `entries` with `e` in place of the entry of the same tag (added when absent).
pub fn with(mut entries: Vec<Ent>, e: Ent) -> Vec<Ent> {
    entries.retain(|o| o.tag != e.tag);
    entries.push(e);
    entries
}

/// `entries` without `tag`.
pub fn without(mut entries: Vec<Ent>, tag: u16) -> Vec<Ent> {
    entries.retain(|o| o.tag != tag);
    entries
}

/// The value bytes of the entry `tag` of `entries`.
pub fn bytes_of(entries: &[Ent], tag: u16) -> Vec<u8> {
    match &entries.iter().find(|e| e.tag == tag).expect("the tag").val {
        Val::Bytes(b) => b.clone(),
        Val::At(_) => panic!("a raw entry"),
    }
}

/// The pattern the tests paint: pixel (x, y) = (x, y, x ^ y), as [`crate::slides::pixel`].
pub fn px(x: u32, y: u32) -> [u8; 3] {
    [x as u8, y as u8, (x ^ y) as u8]
}

/// `s` as the text entry `tag`.
pub fn ascii(tag: u16, s: &str) -> Ent {
    W::classic().ascii(tag, s)
}

/// One uncompressed RGB strip of `width` x `height` pixels of [`px`], appended; its entries.
pub fn stripped(w: &mut W, width: u32, height: u32) -> Vec<Ent> {
    let mut data = Vec::new();
    for y in 0..height {
        for x in 0..width {
            data.extend_from_slice(&px(x, y));
        }
    }
    let at = w.blob(&data);
    let mut e = w.rgb_tags(width, height);
    e.extend([w.long(273, at as u32), w.long(279, data.len() as u32)]);
    e
}

/// A 64 x 48 level of 16-pixel tiles of [`px`] with `tags`, and its 32 x 24 half.
pub fn pyramid(tags: Vec<Ent>) -> Vec<u8> {
    pyramid_and([tags, vec![]], |_| vec![])
}

/// The levels of [`pyramid`], each with its tags, then the directories `more` writes.
pub fn pyramid_and(tags: [Vec<Ent>; 2], more: impl FnOnce(&mut W) -> Vec<Vec<Ent>>) -> Vec<u8> {
    let mut w = W::classic();
    let [tags0, tags1] = tags;
    let e0 = tags0.into_iter().fold(w.rgb_tiled(64, 48, 16, px), with);
    let half = w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y));
    let e1 = tags1.into_iter().fold(half, with);
    let more = more(&mut w);
    let mut dirs = vec![w.ifd(&e0), w.ifd(&e1)];
    for e in more {
        dirs.push(w.ifd(&e));
    }
    w.chain(&dirs);
    w.finish()
}

/// `bytes` written to `name` in a fresh directory.
pub fn write(name: &str, bytes: &[u8]) -> (PathBuf, TempDir) {
    let dir = TempDir::new(&format!("tiff-{name}"));
    let p = dir.0.join(name);
    std::fs::write(&p, bytes).unwrap();
    (p, dir)
}

/// One NDPI entry: tag, type, count, low 32 bits of the value field, high 32 bits.
pub type NdpiEnt = (u16, u16, u32, u32, u32);

/// A little-endian NDPI: classic entries, 8-byte next pointers, a block of high words after
/// each directory. `blobs` are appended first (their offsets returned in order to `dirs`, which
/// builds the directories from them). Returns the file and, per directory, its offset and the
/// position of its 8-byte next pointer.
pub fn ndpi(
    blobs: &[&[u8]],
    dirs: impl Fn(&[u32]) -> Vec<Vec<NdpiEnt>>,
) -> (Vec<u8>, Vec<(u64, usize)>) {
    let mut f = b"II*\0".to_vec();
    f.extend_from_slice(&[0; 8]);
    let mut at = Vec::new();
    for b in blobs {
        if f.len() % 2 == 1 {
            f.push(0);
        }
        at.push(f.len() as u32);
        f.extend_from_slice(b);
    }
    let dirs = dirs(&at);
    let mut link = 4usize;
    let mut links = Vec::new();
    for mut d in dirs {
        d.sort_by_key(|e| e.0);
        if f.len() % 2 == 1 {
            f.push(0);
        }
        let here = f.len() as u64;
        f[link..link + 8].copy_from_slice(&here.to_le_bytes());
        f.extend_from_slice(&(d.len() as u16).to_le_bytes());
        for &(tag, typ, count, lo, _) in &d {
            f.extend_from_slice(&tag.to_le_bytes());
            f.extend_from_slice(&typ.to_le_bytes());
            f.extend_from_slice(&count.to_le_bytes());
            f.extend_from_slice(&lo.to_le_bytes());
        }
        link = f.len();
        links.push((here, link));
        f.extend_from_slice(&[0; 8]);
        for &(.., hi) in &d {
            f.extend_from_slice(&hi.to_le_bytes());
        }
    }
    (f, links)
}
