//! Hulsken codeblock decoder: Huffman-coded bitplanes with zero runs, 4x4-block sample order,
//! sign-magnitude coefficients.

use std::cell::RefCell;

use crate::{
    core::{
        buf::append_with,
        cursor::saturating_usize,
        error::{CodecName, Result, decode_err},
    },
    formats::fields::{le_u32, le_u64},
};

/// 8 bits -> eight 16-bit lanes of 0/1 (lane q = bit q).
static BYTE: [u128; 256] = {
    let mut t = [0u128; 256];
    let mut n = 0;
    while n < 256 {
        let mut q = 0;
        while q < 8 {
            t[n] |= (((n >> q) & 1) as u128) << (16 * q);
            q += 1;
        }
        n += 1;
    }
    t
};

/// Four sign-magnitude 16-bit lanes to two's complement (-0 stays 0).
#[inline(always)]
fn twos(x: u64) -> u64 {
    const LOW: u64 = 0x0001_0001_0001_0001;
    let mag = x & 0x7fff_7fff_7fff_7fff;
    // 1 in the lanes whose magnitude is not 0 (no carry: at most 0x7fff + 0x7fff per lane)
    let nz = ((mag + 0x7fff_7fff_7fff_7fff) >> 15) & LOW;
    let neg = (x >> 15) & LOW & nz;
    // !mag + 1 per negative lane: at most 0xffff, no carry
    (mag ^ (neg * 0xffff)) + neg
}

/// Per-thread buffers: a codeblock decode allocates nothing.
struct Scratch {
    padded: Vec<u8>,
    ser: Vec<u8>,
    /// Samples in stream order: 8 per byte position of a bitplane, as 16-bit lanes.
    samples: Vec<u128>,
    fast: Vec<(u8, u8)>,
    /// Huffman codes as read.
    codes: Vec<Code>,
    slow: Vec<Code>,
    /// Bitplanes in stream order: (colour, bit).
    order: Vec<(usize, u32)>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = const {
        RefCell::new(Scratch {
            padded: Vec::new(),
            ser: Vec::new(),
            samples: Vec::new(),
            fast: Vec::new(),
            codes: Vec::new(),
            slow: Vec::new(),
            order: Vec::new(),
        })
    };
}

/// Little-endian bit reader over a zero-padded copy of the block.
struct Bits<'a> {
    buf: &'a [u8],
}

impl Bits<'_> {
    /// At least 57 valid bits starting at bit `pos`.
    #[inline(always)]
    fn peek(&self, pos: usize) -> u64 {
        let i = pos >> 3;
        // callers keep pos < 8 * (len - 16): the 8 bytes are inside the zero padding
        debug_assert!(i + 8 <= self.buf.len());
        le_u64(self.buf, i).unwrap_or(0) >> (pos & 7)
    }
}

const FAST_BITS: u32 = 12;

/// One Huffman code: `len` bits (the first read is the lowest) standing for `sym`.
#[derive(Clone, Copy)]
struct Code {
    code: u32,
    /// At most 32 (longer is refused while reading the tree).
    len: u8,
    sym: u8,
}

struct Huffman<'a> {
    /// (symbol, length) for every FAST_BITS-bit prefix; length 0 = no short code.
    fast: &'a [(u8, u8)],
    /// Longer codes, shortest first.
    slow: &'a [Code],
    one_leaf: Option<u8>,
}

impl Huffman<'_> {
    #[inline(always)]
    fn decode(&self, v: u64) -> Option<(u8, u32)> {
        if let Some(s) = self.one_leaf {
            return Some((s, 1));
        }
        let (s, l) = self.fast[(v & ((1 << FAST_BITS) - 1)) as usize];
        if l != 0 {
            return Some((s, u32::from(l)));
        }
        for &Code { code, len, sym } in self.slow {
            if (v & ((1u64 << len) - 1)) as u32 == code {
                return Some((sym, u32::from(len)));
            }
        }
        None
    }
}

/// Zero runs in the message: their symbol and its code, the bits of a count, and what a count
/// adds (v2 counts runs from 1).
struct Runs {
    sym: u8,
    code: u32,
    len: u32,
    zc: u32,
    plus: u64,
}

/// Decodes the message (Huffman symbols and zero runs) from bit `pos` into `ser` (zeroed: runs
/// are skipped). Returns the number of bytes it describes, which the last run may take past
/// `ser.len()`. A function of its own: its arguments do not alias, so the loop keeps the table
/// and the output in registers (stores to a scratch buffer reached through the thread-local made
/// it reload them for every symbol).
#[inline(never)]
fn message(
    bits: &Bits,
    mut pos: usize,
    total: usize,
    table: &Huffman,
    runs: &Runs,
    ser: &mut [u8],
) -> Result<usize> {
    let ser_len = ser.len();
    let cmask = (1u64 << runs.zc) - 1;
    let mut n = 0usize;
    // the next bits in a register (`left` of them valid), reloaded when fewer than a code's
    // longest (32)
    let (mut word, mut left) = (bits.peek(pos), 57u32);
    while pos < total && n < ser_len {
        if left < 32 {
            (word, left) = (bits.peek(pos), 57);
        }
        let (sym, len) = table
            .decode(word)
            .ok_or_else(|| decode_err(CodecName::Hulsken, "Hulsken: unknown symbol"))?;
        pos += len as usize;
        word >>= len;
        left -= len;
        if sym != runs.sym {
            ser[n] = sym;
            n += 1;
            continue;
        }
        left = 0;
        let mut count = bits.peek(pos) & cmask;
        pos += runs.zc as usize;
        if count == 0 {
            ser[n] = sym;
            n += 1;
            continue;
        }
        let mut actual = count + runs.plus;
        if n as u64 + actual >= ser_len as u64 || pos >= total {
            n = n.saturating_add(saturating_usize(actual));
            break;
        }
        loop {
            let p = bits.peek(pos);
            if (p & ((1u64 << runs.len) - 1)) as u32 != runs.code {
                actual = count + runs.plus;
                break;
            }
            count = (count << runs.zc) | ((p >> runs.len) & cmask);
            pos += (runs.len + runs.zc) as usize;
            actual = count.saturating_add(runs.plus);
            if n as u64 + actual >= ser_len as u64 || pos >= total {
                break;
            }
        }
        n = n.saturating_add(saturating_usize(actual));
    }
    Ok(n)
}

/// Appends the `len` coefficients of one codeblock to `out` (planes of `w*h` values: LL, or HL
/// LH HH; planes the stream lacks are 0).
pub(crate) fn decode(
    data: &[u8],
    w: usize,
    h: usize,
    coefficient: u32,
    version: u32,
    out: &mut Vec<i16>,
    len: usize,
) -> Result<()> {
    SCRATCH.with_borrow_mut(|sc| decode_with(sc, data, w, h, coefficient, version, out, len))
}

#[allow(clippy::needless_range_loop, clippy::too_many_arguments)]
fn decode_with(
    sc: &mut Scratch,
    data: &[u8],
    w: usize,
    h: usize,
    coefficient: u32,
    version: u32,
    out: &mut Vec<i16>,
    len: usize,
) -> Result<()> {
    let mut cc = if coefficient == 1 { 3 } else { 1 };
    let n_s = w * h;
    let start = out.len();
    if data.len() <= 8 {
        out.resize(start + len, 0);
        return Ok(());
    }
    let Scratch {
        padded,
        ser,
        samples,
        fast,
        codes,
        slow,
        order,
    } = sc;
    padded.clear();
    padded.extend_from_slice(data);
    padded.extend_from_slice(&[0; 16]);
    let bits = Bits { buf: padded };
    let total = data.len() * 8;
    let mut masks = [0xffffu16; 3];
    let (ser_len, bp) = if version == 1 {
        // inside the 9 bytes or more checked above
        let ser_len = le_u32(data, 0)
            .ok_or_else(|| decode_err(CodecName::Hulsken, "Hulsken: bad serialized length"))?;
        (ser_len as usize, 4)
    } else {
        let mut m = [0u16; 3];
        for (c, v) in m.iter_mut().enumerate().take(cc) {
            *v = u16::from_le_bytes([data[2 * c], data[2 * c + 1]]);
        }
        masks = m;
        let planes: u32 = masks[..cc].iter().map(|m| m.count_ones()).sum();
        (planes as usize * (n_s / 8), 2 * cc)
    };
    if ser_len > 2 * cc * n_s * 2 || data.len() < bp + 2 {
        return Err(decode_err(
            CodecName::Hulsken,
            "Hulsken: bad serialized length",
        ));
    }
    let zr_sym = data[bp];
    let zc = u32::from(data[bp + 1]);
    if zc > 32 {
        return Err(decode_err(
            CodecName::Hulsken,
            "Hulsken: bad zero counter size",
        ));
    }
    let mut pos = (bp + 2) * 8;
    if version == 2 {
        let agg = masks[..cc].iter().fold(0u16, |a, m| a | m);
        let nptr = agg.count_ones() as usize;
        if ser_len > 0 && nptr > 1 {
            let ptr_bits = (usize::BITS - 1 - ser_len.leading_zeros()) as usize + 5;
            pos += (nptr - 1) * ptr_bits;
        }
    }

    // Huffman tree, serialized depth first
    codes.clear();
    let (mut code, mut size) = (0u32, 0u32);
    loop {
        if pos >= total {
            return Err(decode_err(
                CodecName::Hulsken,
                "Hulsken: Huffman table past the end",
            ));
        }
        while bits.peek(pos) & 1 == 0 {
            pos += 1;
            size += 1;
            if size > 32 || pos >= total {
                return Err(decode_err(CodecName::Hulsken, "Hulsken: bad Huffman table"));
            }
        }
        pos += 1;
        let sym = (bits.peek(pos) & 0xff) as u8;
        pos += 8;
        // size <= 32, checked above
        codes.push(Code {
            code,
            len: size as u8,
            sym,
        });
        // a tree of byte symbols has at most 256 leaves; more would be scanned per symbol
        if codes.len() > 256 {
            return Err(decode_err(CodecName::Hulsken, "Hulsken: bad Huffman table"));
        }
        if size == 0 {
            break;
        }
        let mut hb = 1u32 << (size - 1);
        while code & hb != 0 {
            size -= 1;
            if size == 0 {
                break;
            }
            code &= hb - 1;
            hb >>= 1;
        }
        if size == 0 {
            break;
        }
        code |= hb;
    }
    fast.clear();
    fast.resize(1 << FAST_BITS, (0, 0));
    slow.clear();
    let one_leaf = match codes.as_slice() {
        [only] if only.len == 0 => Some(only.sym),
        _ => None,
    };
    let mut zr = (0u32, 1u32);
    for &c in codes.iter() {
        if c.sym == zr_sym {
            zr = (c.code, u32::from(c.len).max(1));
        }
        if one_leaf.is_some() {
            continue;
        }
        if u32::from(c.len) <= FAST_BITS {
            let step = 1usize << c.len;
            let mut i = c.code as usize;
            while i < 1 << FAST_BITS {
                fast[i] = (c.sym, c.len);
                i += step;
            }
        } else {
            slow.push(c);
        }
    }
    slow.sort_by_key(|c| c.len);
    let table = Huffman {
        fast,
        slow,
        one_leaf,
    };
    let (zr_code, zr_len) = zr;
    let plus = u64::from(version == 2);

    // message: symbols, zero runs
    ser.clear();
    ser.resize(ser_len, 0);
    let runs = Runs {
        sym: zr_sym,
        code: zr_code,
        len: zr_len,
        zc,
        plus,
    };
    let n = message(&bits, pos, total, &table, &runs, ser)?;
    // version 2 states no length: the planes of its masks do. A message that ends before them is
    // of a cut or damaged codeblock, and the rest would read as zeros
    if version == 2 && n < ser_len {
        return Err(decode_err(
            CodecName::Hulsken,
            "Hulsken: the message ends before its bitplanes",
        ));
    }

    let bpp = n_s / 8;
    let mut total_planes = if version == 2 {
        masks[..cc].iter().map(|m| m.count_ones() as usize).sum()
    } else {
        16 * cc
    };
    if version == 1 {
        let extra = (n * 8) % n_s;
        if extra > 0 {
            if cc != 1 && extra == 16 {
                cc = 1;
            } else if cc != 3 && extra == 48 {
                cc = 3;
            }
            total_planes = 16 * cc;
        }
        // an LL codeblock (one plane) whose stream says three
        if cc * n_s > len {
            return Err(decode_err(
                CodecName::Hulsken,
                "Hulsken: more colour planes than the codeblock has",
            ));
        }
        if n < total_planes * bpp {
            if n < 2 * cc || n > ser.len() {
                return Err(decode_err(CodecName::Hulsken, "Hulsken: missing bitmasks"));
            }
            for c in 0..cc {
                let at = n - 2 * cc + 2 * c;
                masks[c] = u16::from_le_bytes([ser[at], ser[at + 1]]);
            }
            for m in masks.iter_mut().skip(cc) {
                *m = 0;
            }
            total_planes = masks[..cc].iter().map(|m| m.count_ones() as usize).sum();
        }
    }
    order.clear();
    if version == 1 {
        for (c, &m) in masks.iter().enumerate().take(cc) {
            for b in 0..16 {
                if m >> b & 1 != 0 {
                    order.push((c, if b == 0 { 15 } else { b - 1 }));
                }
            }
        }
    } else {
        for b in 0..16 {
            for (c, &m) in masks.iter().enumerate().take(cc) {
                if m >> b & 1 != 0 {
                    order.push((c, 15 - b));
                }
            }
        }
    }
    if order.len() != total_planes || total_planes * bpp > ser.len() {
        return Err(decode_err(
            CodecName::Hulsken,
            "Hulsken: bitplane count mismatch",
        ));
    }
    // bitplanes -> 16-bit sign-magnitude samples in stream order: byte j of a plane holds
    // samples 8j..8j+8 (eight 16-bit lanes of one u128; the lanes hold 0/1 before the shift, so
    // it stays inside them); all-zero words of a plane (sparse high planes) are skipped
    samples.clear();
    samples.resize(cc * n_s / 8, 0);
    for (p, &(c, t)) in order.iter().enumerate() {
        let plane = &ser[p * bpp..(p + 1) * bpp];
        let dst = &mut samples[c * bpp..(c + 1) * bpp];
        for (bytes, d) in plane
            .as_chunks::<8>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<8>().0)
        {
            if u64::from_le_bytes(*bytes) == 0 {
                continue;
            }
            for (&b, d) in bytes.iter().zip(d) {
                *d |= BYTE[b as usize] << t;
            }
        }
    }
    if cc * n_s > len {
        return Err(decode_err(
            CodecName::Hulsken,
            "Hulsken: more colour planes than the codeblock has",
        ));
    }
    // to raster order, sign-magnitude -> two's complement: the 8 samples of byte j are two
    // 4-sample rows of 4x4 block j/2 (blocks in raster order), 4 per u64; appended row by row
    let bw = w / 4;
    // whole bands of 4 rows (codeblocks are 128 x 128), one at a time; anything else stays 0
    // (below)
    let rows = if w > 0 && w.is_multiple_of(4) && 4 * w <= 1024 {
        h / 4 * 4
    } else {
        0
    };
    let put = |row: &mut [i16], v: u64| {
        for (o, &b) in row.iter_mut().zip(v.to_le_bytes().as_chunks::<2>().0) {
            *o = i16::from_le_bytes(b);
        }
    };
    if rows > 0 {
        for c in 0..cc {
            let src = &samples[c * bpp..(c + 1) * bpp];
            // band `b` (4 rows) into `band`
            let fill = |band: &mut [i16], b: usize| {
                let blocks = &src[b * 2 * bw..][..2 * bw];
                for (gx, pair) in blocks.as_chunks::<2>().0.iter().enumerate() {
                    for (half, &v) in pair.iter().enumerate() {
                        let r = half * 2 * w + gx * 4;
                        put(&mut band[r..r + 4], twos(v as u64));
                        put(&mut band[r + w..r + w + 4], twos((v >> 64) as u64));
                    }
                }
            };
            // a chunk is one band (128-wide codeblocks, the hot path) or several (narrower ones)
            append_with(out, rows * w, 4 * w, |at, chunk| {
                let first = at / (4 * w);
                if chunk.len() == 4 * w {
                    fill(chunk, first);
                } else {
                    for (k, band) in chunk.chunks_exact_mut(4 * w).enumerate() {
                        fill(band, first + k);
                    }
                }
            });
        }
    }
    // planes the stream does not hold (and rows past whole bands) are 0
    out.resize(start + len, 0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// Little-endian bit writer: bit k of a value at the next position.
    #[derive(Default)]
    struct W {
        bytes: Vec<u8>,
        n: usize,
    }

    impl W {
        fn put(&mut self, v: u64, len: u32) -> &mut Self {
            for k in 0..len {
                if self.n.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                if k < 64 && v >> k & 1 == 1 {
                    *self.bytes.last_mut().unwrap() |= 1 << (self.n % 8);
                }
                self.n += 1;
            }
            self
        }
    }

    /// A complete tree of depth 8, serialized depth first: leaf i is symbol i, code
    /// `reverse_bits(i)`; every byte is then its own 8-bit code.
    fn bytes_tree(w: &mut W) {
        for i in 0..256u32 {
            let zeros = if i == 0 { 8 } else { i.trailing_zeros() };
            w.put(0, zeros).put(1, 1).put(u64::from(i), 8);
        }
    }

    fn byte(w: &mut W, b: u8) {
        w.put(u64::from(b.reverse_bits()), 8);
    }

    /// Codeblock of the tests: 128 wide (as the readers decode them), two bands of 4 rows.
    const W8: usize = 128;
    const N: usize = W8 * 8;
    /// Bytes of one bitplane.
    const BPP: usize = N / 8;

    /// A version 2 stream of one colour: mask, zero-run symbol and counter size, the pointers
    /// skipped for masks of more than one plane, a byte tree, then `msg` written by the closure.
    fn v2(mask: u16, zr: u8, zc: u8, msg: impl Fn(&mut W)) -> Vec<u8> {
        let mut w = W::default();
        w.put(u64::from(mask), 16)
            .put(u64::from(zr), 8)
            .put(u64::from(zc), 8);
        let planes = mask.count_ones() as usize;
        let ser_len = planes * BPP;
        if planes > 1 {
            let ptr_bits = (usize::BITS - 1 - ser_len.leading_zeros()) + 5;
            w.put(0, (planes as u32 - 1) * ptr_bits);
        }
        bytes_tree(&mut w);
        msg(&mut w);
        // past the message: what the decoder must not need
        w.bytes.extend_from_slice(&[0; 4]);
        w.bytes
    }

    fn literal(ser: Vec<u8>) -> impl Fn(&mut W) {
        move |w| ser.iter().for_each(|&b| byte(w, b))
    }

    /// `planes` bitplanes of zeros but for the bytes given.
    fn planes(n: usize, set: &[(usize, u8)]) -> Vec<u8> {
        let mut v = vec![0; n * BPP];
        for &(i, b) in set {
            v[i] = b;
        }
        v
    }

    /// Decodes a 128 x 8 codeblock of one plane after two values already there.
    fn decode8(data: &[u8], version: u32) -> Result<Vec<i16>> {
        let mut out = vec![-5, -6];
        decode(data, W8, 8, 0, version, &mut out, N)?;
        assert_eq!(&out[..2], &[-5, -6]);
        Ok(out[2..].to_vec())
    }

    fn with(ones: &[(usize, i16)]) -> Vec<i16> {
        let mut v = vec![0i16; N];
        for &(i, x) in ones {
            v[i] = x;
        }
        v
    }

    #[rstest]
    #[case::zero(0, 0)]
    #[case::one(1, 1)]
    #[case::minus_one(0x8001, 0xffff)]
    #[case::minus_zero(0x8000, 0)]
    #[case::largest(0x7fff, 0x7fff)]
    #[case::smallest(0xffff, 0x8001)]
    #[case::four_lanes(0x8001_0001_8000_7fff, 0xffff_0001_0000_7fff)]
    #[case::all_minus_zero(0x8000_8000_8000_8000, 0)]
    #[case::all_smallest(u64::MAX, 0x8001_8001_8001_8001)]
    fn sign_magnitude_lanes(#[case] x: u64, #[case] want: u64) {
        assert_eq!(twos(x), want);
    }

    #[rstest]
    #[case(0, 0)]
    #[case(1, 1)]
    #[case(0x80, 1 << 112)]
    #[case(0b1010_0101, 1 | 1 << 32 | 1 << 80 | 1 << 112)]
    #[case(0xff, 0x0001_0001_0001_0001_0001_0001_0001_0001)]
    fn byte_to_lanes(#[case] b: usize, #[case] want: u128) {
        assert_eq!(BYTE[b], want);
    }

    #[test]
    fn bit_reader_peeks_from_any_bit() {
        let buf = [0xf0, 0x0f, 0xaa, 0, 0, 0, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0];
        let b = Bits { buf: &buf };
        assert_eq!(b.peek(0), 0xaa0ff0);
        assert_eq!(b.peek(4), 0xaa0ff0 >> 4);
        assert_eq!(b.peek(7), 0xaa0ff0 >> 7);
        assert_eq!(b.peek(8), 0x0100_0000_0000_aa0f);
        assert_eq!(b.peek(64), 1);
    }

    #[test]
    fn huffman_lookup_paths() {
        let mut fast = vec![(0u8, 0u8); 1 << FAST_BITS];
        fast[0b101] = (9, 3);
        let code = |code, len, sym| Code { code, len, sym };
        let slow = [code(0x1fff, 13, 4), code(0x0fff, 14, 5)];
        let h = Huffman {
            fast: &fast,
            slow: &slow,
            one_leaf: None,
        };
        assert_eq!(h.decode(0b101), Some((9, 3)));
        assert_eq!(h.decode(0x1fff), Some((4, 13)));
        assert_eq!(h.decode(0x0fff), Some((5, 14)));
        assert_eq!(h.decode(0x2fff), None);
        assert_eq!(h.decode(0), None);
        let one = Huffman {
            fast: &fast,
            slow: &[],
            one_leaf: Some(7),
        };
        assert_eq!(one.decode(0b101), Some((7, 1)));
    }

    /// Samples in 4 x 4 blocks: byte j of a plane holds samples 8j..8j+8, two rows of block j/2
    /// (rows 0-1, then 2-3), blocks in raster order (32 a band of 4 rows here).
    #[rstest]
    #[case::first_sample(&[(0, 1)], &[0])]
    #[case::row_one(&[(0, 0x10)], &[W8])]
    #[case::row_three(&[(1, 0x10)], &[3 * W8])]
    #[case::second_block(&[(2, 1)], &[4])]
    #[case::row_two_last_column(&[(1, 0x08)], &[2 * W8 + 3])]
    #[case::last_block_of_a_band(&[(63, 0x80)], &[3 * W8 + 127])]
    #[case::second_band(&[(64, 1)], &[4 * W8])]
    #[case::last_sample(&[(127, 0x80)], &[N - 1])]
    fn literal_bytes_to_raster(#[case] set: &[(usize, u8)], #[case] ones: &[usize]) {
        let out = decode8(&v2(0x8000, 0xee, 0, literal(planes(1, set))), 2).unwrap();
        let want: Vec<(usize, i16)> = ones.iter().map(|&i| (i, 1)).collect();
        assert_eq!(out, with(&want));
    }

    #[test]
    fn a_full_plane() {
        let out = decode8(&v2(0x8000, 0xee, 0, literal(vec![0xff; BPP])), 2).unwrap();
        assert_eq!(out, vec![1; N]);
    }

    /// Codeblocks narrower than 48 samples: a chunk of the output (192 samples) holds several
    /// bands of 4 rows.
    // every band of an output chunk is filled: rows 4.. of an 8x8 codeblock are decoded
    #[test]
    fn narrow_codeblocks_keep_their_second_band() {
        let mut w = W::default();
        w.put(0x8000, 16).put(0xee, 8).put(0, 8);
        bytes_tree(&mut w);
        for b in [0, 0, 0, 0, 1, 0, 0, 0] {
            byte(&mut w, b);
        }
        w.bytes.extend_from_slice(&[0; 4]);
        let mut out = Vec::new();
        decode(&w.bytes, 8, 8, 0, 2, &mut out, 64).unwrap();
        let mut want = vec![0i16; 64];
        want[32] = 1;
        assert_eq!(out, want);
    }

    /// Two planes (pointers skipped): the sign plane first in stream order, then bit 0;
    /// magnitude 0 with the sign set is 0.
    #[test]
    fn sign_plane_and_pointers() {
        let ser = planes(2, &[(0, 0b101), (BPP, 0b011), (2 * BPP - 1, 0x80)]);
        let out = decode8(&v2(0x8001, 0xee, 0, literal(ser)), 2).unwrap();
        assert_eq!(out, with(&[(0, -1), (1, 1), (N - 1, 1)]));
        // bit 1 and bit 0 planes: 3 at sample 0
        let ser = planes(2, &[(0, 1), (BPP, 1)]);
        let out = decode8(&v2(0xc000, 0xee, 0, literal(ser)), 2).unwrap();
        assert_eq!(out, with(&[(0, 3)]));
    }

    /// Zero runs (v2 counts from 1): a run, a run whose count is extended by the next code, a
    /// zero count (the symbol itself), a run past the end.
    #[rstest]
    #[case::run_of_four(4, |w: &mut W| { byte(w, 0); w.put(3, 4); for _ in 0..4 { byte(w, 0xff) } }, &[0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff])]
    #[case::zero_count_is_the_symbol(4, |w: &mut W| { byte(w, 0); w.put(0, 4); for _ in 0..7 { byte(w, 0x01) } }, &[0, 1, 1, 1, 1, 1, 1, 1])]
    #[case::two_runs(4, |w: &mut W| { byte(w, 1); byte(w, 0); w.put(0, 4); byte(w, 0); w.put(1, 4); byte(w, 7) }, &[1, 0, 0, 0, 7])]
    // the run code right after a count adds a digit: 0b1 then 0b0 = 2, a run of 3
    #[case::extended_count(1, |w: &mut W| { byte(w, 0); w.put(1, 1); byte(w, 0); w.put(0, 1); byte(w, 7) }, &[0, 0, 0, 7])]
    #[case::run_to_the_end(8, |w: &mut W| { byte(w, 9); byte(w, 0); w.put(200, 8); }, &[9])]
    #[case::thirty_two_bit_counter(32, |w: &mut W| { byte(w, 5); byte(w, 0); w.put(u64::from(u32::MAX), 32); }, &[5])]
    fn zero_runs(#[case] zc: u8, #[case] msg: fn(&mut W), #[case] ser: &[u8]) {
        // then zeros to the end of the plane: a run of 8 bits of count at least, all ones
        let whole = |w: &mut W| {
            msg(w);
            for _ in 0..8u32.div_ceil(u32::from(zc)) {
                byte(w, 0);
                w.put(u64::MAX, u32::from(zc));
            }
        };
        let runs = decode8(&v2(0x8000, 0, zc, whole), 2).unwrap();
        let mut full = ser.to_vec();
        full.resize(BPP, 0);
        let lit = decode8(&v2(0x8000, 0xee, 0, literal(full)), 2).unwrap();
        assert_eq!(runs, lit);
        assert_eq!(
            runs.iter().filter(|&&v| v != 0).count(),
            ser.iter().map(|b| b.count_ones() as usize).sum::<usize>()
        );
    }

    /// Codes longer than the 12-bit table: a comb tree (leaf k at depth k, 13 deep), and a
    /// one-leaf tree (one bit a symbol).
    #[test]
    fn long_codes_and_one_leaf_trees() {
        let mut w = W::default();
        w.put(0x8000, 16).put(0xee, 8).put(0, 8);
        for k in 1..=13u64 {
            w.put(0, 1).put(1, 1).put(k * 10, 8);
        }
        w.put(1, 1).put(0xab, 8);
        let leaf = |w: &mut W, k: u32| {
            w.put((1 << (k - 1)) - 1, k);
        };
        // 0xab (13 ones), 130 (leaf 13), 10 (leaf 1), 120 (leaf 12), 20 (leaf 2)
        w.put(0x1fff, 13);
        leaf(&mut w, 13);
        leaf(&mut w, 1);
        leaf(&mut w, 12);
        for _ in 0..4 {
            leaf(&mut w, 2);
        }
        w.bytes.extend_from_slice(&[0; 16]);
        let out = decode8(&w.bytes, 2).unwrap();
        // the rest of the plane: leaf 1 (10) for every zero bit after the message
        let mut ser = vec![0xab, 130, 10, 120, 20, 20, 20, 20];
        let used: usize = 32 + 13 * 10 + 9 + 13 + 13 + 1 + 12 + 4 * 2;
        ser.extend(std::iter::repeat_n(10, w.bytes.len() * 8 - used));
        ser.resize(BPP, 0);
        assert_eq!(out, decode8(&v2(0x8000, 0xee, 0, literal(ser)), 2).unwrap());

        let mut w = W::default();
        w.put(0x8000, 16)
            .put(0xee, 8)
            .put(0, 8)
            .put(1, 1)
            .put(0x11, 8);
        w.put(0, BPP as u32);
        assert_eq!(
            decode8(&w.bytes, 2).unwrap(),
            decode8(&v2(0x8000, 0xee, 0, literal(vec![0x11; BPP])), 2).unwrap()
        );
    }

    /// Version 1: the serialized length up front, the bitmask after the planes, bit 0 of the
    /// mask the sign plane, bit b > 0 plane b - 1.
    #[rstest]
    #[case::bit_0(0x0002, &[(0, 0b11)], &[(0, 1), (1, 1)])]
    #[case::sign_and_bit_0(0x0003, &[(0, 0b10), (BPP, 0b11)], &[(0, 1), (1, -1)])]
    #[case::bit_15(0x8000, &[(0, 1)], &[(0, 1 << 14)])]
    fn version_1_masks_after_the_planes(
        #[case] mask: u16,
        #[case] set: &[(usize, u8)],
        #[case] want: &[(usize, i16)],
    ) {
        let n = mask.count_ones() as usize;
        let mut ser = planes(n, set);
        ser.extend_from_slice(&mask.to_le_bytes());
        let mut w = W::default();
        w.put(ser.len() as u64, 32).put(0xee, 8).put(0, 8);
        bytes_tree(&mut w);
        ser.iter().for_each(|&b| byte(&mut w, b));
        w.bytes.extend_from_slice(&[0; 4]);
        assert_eq!(decode8(&w.bytes, 1).unwrap(), with(want));
    }

    /// Blocks of 8 bytes or fewer are all zero (appended after what `out` holds).
    #[rstest]
    #[case::empty(0)]
    #[case::one(1)]
    #[case::eight(8)]
    fn tiny_blocks_are_zero(#[case] n: usize, #[values(1, 2)] version: u32) {
        assert_eq!(decode8(&vec![0xff; n], version).unwrap(), vec![0; N]);
    }

    fn err(data: &[u8], coefficient: u32, version: u32, len: usize) -> String {
        let mut out = Vec::new();
        decode(data, W8, 8, coefficient, version, &mut out, len)
            .unwrap_err()
            .to_string()
    }

    #[rstest]
    #[case::zero_counter_33({ let mut w = W::default(); w.put(0x8000, 16).put(0, 8).put(33, 8).put(0, 64); w.bytes }, 2, "bad zero counter size")]
    #[case::v1_length_past_the_block({ let mut w = W::default(); w.put(4097, 32).put(0, 8).put(0, 8).put(0, 64); w.bytes }, 1, "bad serialized length")]
    #[case::v1_length_max({ let mut w = W::default(); w.put(u64::from(u32::MAX), 32).put(0, 64); w.bytes }, 1, "bad serialized length")]
    #[case::thirty_three_zeros({ let mut w = W::default(); w.put(0x8000, 16).put(0, 16).put(0, 40); w.bytes }, 2, "bad Huffman table")]
    #[case::table_ends_at_a_leaf({ let mut w = W::default(); w.put(0x8000, 16).put(0, 16).put(0, 31).put(1, 1).put(0, 8); w.bytes }, 2, "Huffman table past the end")]
    #[case::table_of_257_leaves({
        let mut w = W::default();
        w.put(0x8000, 16).put(0, 16);
        for i in 0..512u32 { w.put(0, if i == 0 { 9 } else { i.trailing_zeros() }).put(1, 1).put(0, 8); }
        w.bytes
    }, 2, "bad Huffman table")]
    #[case::v1_no_room_for_masks({ let mut w = W::default(); w.put(1, 32).put(0xee, 8).put(0, 8); bytes_tree(&mut w); byte(&mut w, 1); w.bytes.extend_from_slice(&[0; 4]); w.bytes }, 1, "missing bitmasks")]
    #[case::v2_message_cut(v2(0x8000, 0xee, 0, literal(vec![1; 8])), 2, "the message ends before its bitplanes")]
    fn refused_streams(#[case] data: Vec<u8>, #[case] version: u32, #[case] what: &str) {
        let e = err(&data, 0, version, N);
        assert_eq!(e, format!("Hulsken decode error: Hulsken: {what}"));
    }

    /// A highpass stream (three colours) for a codeblock of one plane.
    #[test]
    fn more_planes_than_the_codeblock() {
        let mut w = W::default();
        w.put(0x8000, 16)
            .put(0x8000, 16)
            .put(0x8000, 16)
            .put(0xee, 8)
            .put(0, 8);
        bytes_tree(&mut w);
        for _ in 0..3 * BPP {
            byte(&mut w, 1);
        }
        w.bytes.extend_from_slice(&[0; 4]);
        let e = err(&w.bytes, 1, 2, N);
        assert!(
            e.contains("more colour planes than the codeblock has"),
            "{e}"
        );
        // with room for the three: lane 0 of every byte, in each colour
        let mut out = Vec::new();
        decode(&w.bytes, W8, 8, 1, 2, &mut out, 3 * N).unwrap();
        assert_eq!(out.iter().filter(|&&v| v == 1).count(), 3 * BPP);
        for c in 0..3 {
            assert_eq!(&out[c * N..c * N + 5], &[1, 0, 0, 0, 1]);
            assert_eq!(out[c * N + 2 * W8], 1);
        }
    }

    /// Random codeblocks: errors or coefficients, never a panic or a read past the block.
    #[test]
    fn random_codeblocks_do_not_panic() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            x.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        };
        let mut out = Vec::new();
        for k in 0..3000 {
            let n = 9 + (next() % 6000) as usize;
            let data: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            let (coefficient, version) = ((k % 2) as u32, 1 + (k / 2 % 2) as u32);
            // as the readers call it: three planes for highpass codeblocks, one for LL
            let planes = if coefficient == 1 { 3 } else { 1 };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                out.clear();
                let _ = decode(
                    &data,
                    128,
                    128,
                    coefficient,
                    version,
                    &mut out,
                    planes * 128 * 128,
                );
            }));
            assert!(r.is_ok(), "case {k} panicked");
        }
    }
}
