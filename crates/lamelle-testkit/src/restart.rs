//! Baseline JPEGs with restart markers, encoded here, DC-only: every 8 x 8 MCU is one grey
//! level, decoded exactly at every scale. The NDPI and VMS tests build their strips and grids
//! with it.

/// Bits of entropy-coded data, 0xFF stuffed.
#[derive(Default)]
pub struct Bits {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Bits {
    pub fn put(&mut self, v: u32, len: u32) {
        for i in (0..len).rev() {
            self.acc = self.acc << 1 | (v >> i & 1);
            self.n += 1;
            if self.n == 8 {
                let b = self.acc as u8;
                self.out.push(b);
                if b == 0xff {
                    self.out.push(0);
                }
                (self.acc, self.n) = (0, 0);
            }
        }
    }

    /// Pads the last byte with 1 bits.
    pub fn flush(&mut self) {
        while self.n != 0 {
            self.put(1, 1);
        }
    }
}

/// A grey baseline JPEG of `cols` x `rows` MCUs of 8 x 8 (4:4:4), restart interval `ri` MCUs,
/// MCU (x, y) of grey `grey(x, y)`. Returns the bytes and the offset of the first entropy byte
/// of each MCU row (what an `.opt` file records).
pub fn jpeg(cols: u32, rows: u32, ri: u32, grey: impl Fn(u32, u32) -> u8) -> (Vec<u8>, Vec<u64>) {
    encode(cols, rows, ri, 3, grey)
}

/// [`jpeg`] of `components` components, 1 or 3: past the first, they hold no colour.
fn encode(
    cols: u32,
    rows: u32,
    ri: u32,
    components: u8,
    grey: impl Fn(u32, u32) -> u8,
) -> (Vec<u8>, Vec<u64>) {
    let mut f = vec![0xff, 0xd8];
    // quantization: all 1
    f.extend_from_slice(&[0xff, 0xdb, 0, 67, 0]);
    f.extend_from_slice(&[1; 64]);
    f.extend_from_slice(&[0xff, 0xc0, 0, 8 + 3 * components, 8]);
    f.extend_from_slice(&((rows * 8) as u16).to_be_bytes());
    f.extend_from_slice(&((cols * 8) as u16).to_be_bytes());
    f.push(components);
    f.extend((1..=components).flat_map(|c| [c, 0x11, 0]));
    // DC: categories 0 to 11, 4-bit codes 0000 to 1011
    f.extend_from_slice(&[0xff, 0xc4, 0, 31, 0x00]);
    let mut counts = [0u8; 16];
    counts[3] = 12;
    f.extend_from_slice(&counts);
    f.extend(0..12u8);
    // AC: end of block "00" (and an unused symbol "01")
    f.extend_from_slice(&[0xff, 0xc4, 0, 21, 0x10]);
    let mut counts = [0u8; 16];
    counts[1] = 2;
    f.extend_from_slice(&counts);
    f.extend_from_slice(&[0x00, 0x01]);
    f.extend_from_slice(&[0xff, 0xdd, 0, 4]);
    f.extend_from_slice(&(ri as u16).to_be_bytes());
    f.extend_from_slice(&[0xff, 0xda, 0, 6 + 2 * components, components]);
    f.extend((1..=components).flat_map(|c| [c, 0]));
    f.extend_from_slice(&[0, 63, 0]);
    let mut row_starts = Vec::new();
    let total = cols * rows;
    let mut rst = 0u8;
    let mut bits = Bits::default();
    let mut pred = 0i32;
    for i in 0..total {
        let (x, y) = (i % cols, i / cols);
        if x == 0 {
            row_starts.push((f.len() + bits.out.len()) as u64);
        }
        let dc = 8 * (i32::from(grey(x, y)) - 128);
        let d = dc - pred;
        pred = dc;
        let s = if d == 0 {
            0
        } else {
            32 - d.unsigned_abs().leading_zeros()
        };
        bits.put(s, 4);
        if s > 0 {
            let v = if d >= 0 { d } else { d + (1 << s) - 1 };
            bits.put(v as u32, s);
        }
        bits.put(0, 2);
        for _ in 1..components {
            bits.put(0, 4);
            bits.put(0, 2);
        }
        if (i + 1) % ri == 0 && i + 1 < total {
            bits.flush();
            bits.out.extend_from_slice(&[0xff, 0xd0 + rst]);
            rst = (rst + 1) % 8;
            pred = 0;
        }
    }
    bits.flush();
    f.extend_from_slice(&bits.out);
    f.extend_from_slice(&[0xff, 0xd9]);
    (f, row_starts)
}

/// A grey baseline JPEG of `w` x `h` pixels and three components, without restart markers: MCU
/// (x, y) of grey `grey(x, y)`, the MCUs past the edge cut by the frame size.
pub fn grey_jpeg(w: u32, h: u32, grey: impl Fn(u32, u32) -> u8) -> Vec<u8> {
    sized(w, h, 3, grey)
}

/// [`grey_jpeg`] of one component: a stream that holds no colour at all.
pub fn one_component_jpeg(w: u32, h: u32, grey: impl Fn(u32, u32) -> u8) -> Vec<u8> {
    sized(w, h, 1, grey)
}

fn sized(w: u32, h: u32, components: u8, grey: impl Fn(u32, u32) -> u8) -> Vec<u8> {
    let (cols, rows) = (w.div_ceil(8), h.div_ceil(8));
    assert!(
        cols * rows <= 0xffff,
        "{w} x {h}: one restart interval at most"
    );
    let (mut f, _) = encode(cols, rows, cols * rows, components, grey);
    // the frame size: after SOI (2 bytes), the quantization table (69) and the SOF's first 5
    f[76..78].copy_from_slice(&u16::try_from(h).unwrap().to_be_bytes());
    f[78..80].copy_from_slice(&u16::try_from(w).unwrap().to_be_bytes());
    f
}
