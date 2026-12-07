//! Bounds-checked reads of binary data, and conversions to `usize` that never truncate.
//!
//! [`Cursor`] is the only way a parser reads binary data: every read is checked against the
//! bytes it has, and a failed one is [`Error::Corrupt`] naming the blob and the absolute offset.

use std::ops::Range;

use super::error::{Corrupt, CorruptKind, Error, Limit, Result, exceeded};

/// The byte order of the integers a cursor reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Endian {
    Little,
    Big,
}

/// Bounds-checked reader over bytes already in memory. The only way a parser reads binary data.
///
/// A read past the end fails with [`Error::Corrupt`] and leaves the cursor where it was.
#[derive(Clone, Debug)]
pub struct Cursor<'a> {
    bytes: &'a [u8],
    /// The next byte read, within `0..=bytes.len()`.
    pos: usize,
    endian: Endian,
    /// For errors: the blob the bytes come from, and the offset of `bytes[0]` in it.
    blob: Option<u32>,
    base: u64,
}

/// `v` as a `u64`: a `usize` fits on every target the library builds for.
pub(crate) fn wide(v: usize) -> u64 {
    u64::try_from(v).unwrap_or(u64::MAX)
}

macro_rules! readers {
    ($($name:ident: $t:ty;)*) => {$(
        #[doc = concat!("The next `", stringify!($t), "`, in the cursor's byte order.")]
        #[inline]
        pub fn $name(&mut self) -> Result<$t> {
            let b = self.array()?;
            Ok(match self.endian {
                Endian::Little => <$t>::from_le_bytes(b),
                Endian::Big => <$t>::from_be_bytes(b),
            })
        }
    )*};
}

impl<'a> Cursor<'a> {
    pub fn new(bytes: &'a [u8], endian: Endian) -> Self {
        Cursor {
            bytes,
            pos: 0,
            endian,
            blob: None,
            base: 0,
        }
    }

    /// The same cursor, its errors naming blob `blob` and offsets from `base`, the offset of
    /// its first byte in that blob.
    pub fn at(self, blob: u32, base: u64) -> Self {
        Cursor {
            blob: Some(blob),
            base,
            ..self
        }
    }

    pub fn endian(&self) -> Endian {
        self.endian
    }

    /// Where the next read starts, from the cursor's first byte.
    pub fn pos(&self) -> u64 {
        wide(self.pos)
    }

    /// Bytes left after the position.
    pub fn remaining(&self) -> u64 {
        wide(self.bytes.len() - self.pos)
    }

    /// The next `N` bytes.
    #[inline]
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        match self.bytes[self.pos..].first_chunk::<N>() {
            Some(b) => {
                self.pos += N;
                Ok(*b)
            }
            None => Err(self.short(wide(N))),
        }
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    readers! {
        u16: u16;
        u32: u32;
        u64: u64;
        i32: i32;
        i64: i64;
        f32: f32;
        f64: f64;
    }

    /// The next `n` bytes, borrowed.
    pub fn take(&mut self, n: u64) -> Result<&'a [u8]> {
        let end = self.end_of(n)?;
        let b = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(b)
    }

    /// Moves past the next `n` bytes.
    pub fn skip(&mut self, n: u64) -> Result<()> {
        self.pos = self.end_of(n)?;
        Ok(())
    }

    /// Moves to `pos`, from the cursor's first byte: at most its length.
    pub fn seek(&mut self, pos: u64) -> Result<()> {
        match usize::try_from(pos) {
            Ok(p) if p <= self.bytes.len() => {
                self.pos = p;
                Ok(())
            }
            _ => Err(self.outside(pos, pos)),
        }
    }

    /// A cursor over `range` of this cursor's bytes (from its first byte, whatever the
    /// position), in the same byte order, its errors naming the same blob and offsets.
    pub fn sub(&self, range: Range<u64>) -> Result<Cursor<'a>> {
        let (start, end) = (range.start, range.end);
        match (usize::try_from(start), usize::try_from(end)) {
            (Ok(s), Ok(e)) if s <= e && e <= self.bytes.len() => Ok(Cursor {
                bytes: &self.bytes[s..e],
                pos: 0,
                endian: self.endian,
                blob: self.blob,
                base: self.base.saturating_add(start),
            }),
            _ => Err(self.outside(start, end)),
        }
    }

    /// One past the next `n` bytes, or the error of a read past the end.
    #[inline]
    fn end_of(&self, n: u64) -> Result<usize> {
        match usize::try_from(n) {
            Ok(n) if n <= self.bytes.len() - self.pos => Ok(self.pos + n),
            _ => Err(self.short(n)),
        }
    }

    /// The error of a read of `want` bytes at the position.
    #[cold]
    #[inline(never)]
    fn short(&self, want: u64) -> Error {
        self.corrupt(
            CorruptKind::Truncated,
            self.pos(),
            format!("{want} bytes needed, {} left", self.remaining()),
        )
    }

    /// The error of a position or range `start..end` past the end.
    #[cold]
    #[inline(never)]
    fn outside(&self, start: u64, end: u64) -> Error {
        let len = wide(self.bytes.len());
        let detail = if start == end {
            format!("position {start} past the end of {len} bytes")
        } else {
            format!("range {start}..{end} outside {len} bytes")
        };
        self.corrupt(CorruptKind::OutOfRange, start, detail)
    }

    fn corrupt(&self, what: CorruptKind, at: u64, detail: String) -> Error {
        Error::Corrupt(Corrupt {
            what,
            blob: self.blob,
            offset: Some(self.base.saturating_add(at)),
            detail: detail.into(),
        })
    }
}

/// `v` as a `usize`, or [`Error::LimitExceeded`] of the address space when it does not fit: a
/// size, offset or count read from a file or a server, past 4 GiB on a 32-bit target.
#[inline]
pub fn to_usize(v: u64) -> Result<usize> {
    usize::try_from(v).map_err(|_| exceeded(Limit::AddressSpace, v, wide(usize::MAX)))
}

/// `v` as a `usize`, `usize::MAX` when it does not fit (past 4 GiB on a 32-bit target, or
/// negative): for a bound taken with `min`, or an index, offset or length that a checked use
/// after reports out of range (`get`, a slice bounds check). A large value is never truncated
/// into a valid smaller one, which would read the wrong bytes.
#[inline]
pub fn saturating_usize<T: TryInto<usize>>(v: T) -> usize {
    v.try_into().unwrap_or(usize::MAX)
}

/// `a * b`, or [`Error::LimitExceeded`] of `limit` when the product passes `max` or `u64`
/// (then reported as `u64::MAX`).
#[inline]
pub fn mul(a: u64, b: u64, limit: Limit, max: u64) -> Result<u64> {
    match a.checked_mul(b) {
        Some(p) if p <= max => Ok(p),
        p => Err(exceeded(limit, p.unwrap_or(u64::MAX), max)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_rng::Rng;

    fn corrupt_at(e: Error) -> (CorruptKind, Option<u32>, Option<u64>, String) {
        match e {
            Error::Corrupt(c) => (c.what, c.blob, c.offset, c.detail.into_owned()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn fields_past_the_end_are_errors() {
        let b = [1, 0, 0, 0, 0, 0, 0, 0x80, 2];
        let mut c = Cursor::new(&b, Endian::Little);
        assert_eq!(c.u32().unwrap(), 1);
        assert_eq!(c.remaining(), 5);
        c.seek(5).unwrap();
        let mut be = c.clone();
        assert_eq!(c.u32().unwrap(), 0x0280_0000);
        assert_eq!(
            Cursor::new(&b, Endian::Big)
                .sub(5..9)
                .unwrap()
                .u32()
                .unwrap(),
            0x8002
        );
        assert_eq!(be.u16().unwrap(), 0);
        c.seek(0).unwrap();
        assert_eq!(c.i64().unwrap(), i64::MIN + 1);
        let (kind, blob, offset, detail) = corrupt_at(c.u16().unwrap_err());
        assert_eq!(
            (kind, blob, offset, detail.as_str()),
            (
                CorruptKind::Truncated,
                None,
                Some(8),
                "2 bytes needed, 1 left"
            )
        );
        assert_eq!(c.pos(), 8, "a failed read does not move the cursor");
        assert_eq!(c.u8().unwrap(), 2);
        assert!(c.u8().is_err());
    }

    /// Errors name the blob and the offset in it: the base of the cursor plus the position.
    #[test]
    fn errors_are_located_in_their_blob() {
        let b = [0u8; 16];
        let mut c = Cursor::new(&b, Endian::Big).at(3, 1000);
        c.skip(10).unwrap();
        let e = c.u64().unwrap_err();
        assert_eq!(
            e.to_string(),
            "corrupt file: 8 bytes needed, 6 left (blob 3, offset 1010)"
        );
        let s = c.sub(4..12).unwrap();
        assert_eq!(corrupt_at(s.sub(2..9).unwrap_err()).2, Some(1006));
        let mut s = s;
        s.skip(8).unwrap();
        assert_eq!(corrupt_at(s.u8().unwrap_err()).2, Some(1012));
        assert_eq!(
            corrupt_at(c.clone().seek(17).unwrap_err()),
            (
                CorruptKind::OutOfRange,
                Some(3),
                Some(1017),
                "position 17 past the end of 16 bytes".into()
            )
        );
        assert_eq!(
            corrupt_at(c.sub(5..20).unwrap_err()).3,
            "range 5..20 outside 16 bytes"
        );
        // a base near the end of u64 saturates, it does not wrap
        let mut c = Cursor::new(&b, Endian::Big).at(0, u64::MAX - 4);
        c.skip(16).unwrap();
        assert_eq!(corrupt_at(c.u8().unwrap_err()).2, Some(u64::MAX));
    }

    /// Lengths past the address space, and huge ones on 64-bit, fail without truncating.
    #[rstest::rstest]
    fn huge_lengths_are_refused(
        #[values(17, u64::from(u32::MAX), u64::from(u32::MAX) + 1, u64::MAX)] n: u64,
    ) {
        let b = [0u8; 16];
        let mut c = Cursor::new(&b, Endian::Little);
        c.skip(1).unwrap();
        assert!(c.take(n).is_err());
        assert!(c.skip(n).is_err());
        assert!(c.seek(n).is_err());
        assert!(c.sub(0..n).is_err());
        assert!(c.sub(n..n).is_err());
        assert_eq!(c.pos(), 1);
        assert_eq!(c.take(15).unwrap().len(), 15);
        assert_eq!(c.take(0).unwrap().len(), 0);
        assert!(c.take(1).is_err());
    }

    #[test]
    fn subs_are_independent_of_the_position() {
        let b: Vec<u8> = (0..20).collect();
        let mut c = Cursor::new(&b, Endian::Little);
        c.skip(15).unwrap();
        let mut s = c.sub(2..6).unwrap();
        assert_eq!(s.take(4).unwrap(), [2, 3, 4, 5]);
        assert_eq!(c.sub(20..20).unwrap().remaining(), 0);
        // a range that ends before it starts, as a parser could build from a file
        let (start, end) = (6, 2);
        assert!(c.sub(start..end).is_err());
        assert_eq!(c.pos(), 15);
        assert_eq!(s.endian(), Endian::Little);
    }

    #[test]
    fn floats_read_their_bits() {
        let mut b = Vec::new();
        b.extend_from_slice(&1.5f32.to_be_bytes());
        b.extend_from_slice(&(-2.25f64).to_be_bytes());
        b.extend_from_slice(&(-7i32).to_be_bytes());
        let mut c = Cursor::new(&b, Endian::Big);
        assert_eq!(c.f32().unwrap(), 1.5);
        assert_eq!(c.f64().unwrap(), -2.25);
        assert_eq!(c.i32().unwrap(), -7);
        assert_eq!(c.remaining(), 0);
    }

    /// A model of the cursor, written apart from it: positions in `u128`, integers assembled
    /// byte by byte.
    struct Model<'a> {
        bytes: &'a [u8],
        pos: u128,
        little: bool,
        base: u128,
    }

    impl Model<'_> {
        fn len(&self) -> u128 {
            self.bytes.len() as u128
        }

        /// `n` bytes as an unsigned integer, or the offset of a failed read.
        fn uint(&mut self, n: u128) -> std::result::Result<u128, u128> {
            if self.pos + n > self.len() {
                return Err(self.base + self.pos);
            }
            let mut v = 0u128;
            for i in 0..n {
                let k = if self.little { n - 1 - i } else { i };
                v = (v << 8) | u128::from(self.bytes[(self.pos + k) as usize]);
            }
            self.pos += n;
            Ok(v)
        }
    }

    /// Property: random operations on random bytes, in both byte orders, give what the model
    /// gives: the same values, errors at the same offsets, the same positions after.
    #[test]
    fn cursors_match_a_reference_model() {
        let cases = if cfg!(miri) { 40 } else { 3000 };
        let mut rng = Rng::new(0x5eed_c0de);
        for case in 0..cases {
            let len = usize::try_from(rng.below(40)).unwrap();
            let bytes: Vec<u8> = (0..len).map(|_| rng.next_u64() as u8).collect();
            let little = rng.below(2) == 0;
            let base = rng.pick(&[0, 7, 1 << 40]);
            let endian = if little { Endian::Little } else { Endian::Big };
            let mut c = Cursor::new(&bytes, endian).at(5, base);
            let mut m = Model {
                bytes: &bytes,
                pos: 0,
                little,
                base: u128::from(base),
            };
            for step in 0..30 {
                let n = rng.pick(&[0u64, 1, 2, 3, 5, 8, 39, 40, 41, u64::MAX]);
                let at = format!("case {case} step {step}");
                let offset = |e: Error| match e {
                    Error::Corrupt(c) => {
                        assert_eq!(c.blob, Some(5), "{at}");
                        u128::from(c.offset.unwrap())
                    }
                    other => panic!("{at}: {other:?}"),
                };
                match rng.below(12) {
                    0 => assert_eq!(c.u8().map(u128::from).map_err(offset), m.uint(1), "{at}"),
                    1 => assert_eq!(c.u16().map(u128::from).map_err(offset), m.uint(2), "{at}"),
                    2 => assert_eq!(c.u32().map(u128::from).map_err(offset), m.uint(4), "{at}"),
                    3 => assert_eq!(c.u64().map(u128::from).map_err(offset), m.uint(8), "{at}"),
                    4 => assert_eq!(
                        c.i32()
                            .map(|v| u128::from(v.cast_unsigned()))
                            .map_err(offset),
                        m.uint(4),
                        "{at}"
                    ),
                    5 => assert_eq!(
                        c.i64()
                            .map(|v| u128::from(v.cast_unsigned()))
                            .map_err(offset),
                        m.uint(8),
                        "{at}"
                    ),
                    6 => assert_eq!(
                        c.f32().map(|v| u128::from(v.to_bits())).map_err(offset),
                        m.uint(4),
                        "{at}"
                    ),
                    7 => assert_eq!(
                        c.f64().map(|v| u128::from(v.to_bits())).map_err(offset),
                        m.uint(8),
                        "{at}"
                    ),
                    8 => {
                        let want = (m.pos + u128::from(n) <= m.len()).then(|| {
                            let s = &bytes[m.pos as usize..(m.pos + u128::from(n)) as usize];
                            m.pos += u128::from(n);
                            s
                        });
                        let got = c.take(n);
                        match want {
                            Some(s) => assert_eq!(got.unwrap(), s, "{at}"),
                            None => assert_eq!(offset(got.unwrap_err()), m.base + m.pos, "{at}"),
                        }
                    }
                    9 => {
                        let ok = m.pos + u128::from(n) <= m.len();
                        let got = c.skip(n);
                        if ok {
                            m.pos += u128::from(n);
                            got.unwrap();
                        } else {
                            assert_eq!(offset(got.unwrap_err()), m.base + m.pos, "{at}");
                        }
                    }
                    10 => {
                        let to = n.min(rng.below(45));
                        let got = c.seek(to);
                        if u128::from(to) <= m.len() {
                            m.pos = u128::from(to);
                            got.unwrap();
                        } else {
                            assert_eq!(offset(got.unwrap_err()), m.base + u128::from(to), "{at}");
                        }
                    }
                    _ => {
                        let (a, b) = (rng.below(45), rng.below(45));
                        let got = c.sub(a..b);
                        if a <= b && u128::from(b) <= m.len() {
                            let mut s = got.unwrap();
                            assert_eq!(s.remaining(), b - a, "{at}");
                            assert_eq!(
                                s.take(b - a).unwrap(),
                                &bytes[a as usize..b as usize],
                                "{at}"
                            );
                            assert_eq!(offset(s.u8().unwrap_err()), m.base + u128::from(b), "{at}");
                        } else {
                            assert_eq!(offset(got.unwrap_err()), m.base + u128::from(a), "{at}");
                        }
                    }
                }
                assert_eq!(u128::from(c.pos()), m.pos, "{at}");
                assert_eq!(u128::from(c.remaining()), m.len() - m.pos, "{at}");
            }
        }
    }

    #[test]
    fn usize_conversions_never_truncate() {
        assert_eq!(to_usize(0).unwrap(), 0);
        assert_eq!(
            to_usize(u64::from(u32::MAX)).unwrap(),
            usize::try_from(u32::MAX).unwrap()
        );
        assert_eq!(saturating_usize(7u64), 7);
        assert_eq!(saturating_usize(-1i64), usize::MAX);
        let big = u64::from(u32::MAX) + 1;
        if usize::BITS == 64 {
            assert_eq!(wide(to_usize(u64::MAX).unwrap()), u64::MAX);
            assert_eq!(wide(saturating_usize(big)), big);
            assert_eq!(wide(saturating_usize(i64::MAX)), i64::MAX.unsigned_abs());
        } else {
            match to_usize(big) {
                Err(Error::LimitExceeded { limit, value, max }) => {
                    assert_eq!(
                        (limit, value, max),
                        (Limit::AddressSpace, big, u64::from(u32::MAX))
                    );
                }
                r => panic!("{r:?}"),
            }
            assert_eq!(saturating_usize(big), usize::MAX);
            assert_eq!(saturating_usize(u64::MAX), usize::MAX);
            assert_eq!(saturating_usize(i64::MAX), usize::MAX);
        }
    }

    #[rstest::rstest]
    #[case::small(3, 4, 100, Ok(12))]
    #[case::at_the_limit(10, 10, 100, Ok(100))]
    #[case::past_the_limit(10, 11, 100, Err(110))]
    #[case::zero(0, u64::MAX, 0, Ok(0))]
    #[case::overflow(u64::MAX, 2, u64::MAX, Err(u64::MAX))]
    #[case::u32_square(u64::from(u32::MAX), u64::from(u32::MAX), 1 << 30, Err(0xffff_fffe_0000_0001))]
    fn products_are_checked_against_their_limit(
        #[case] a: u64,
        #[case] b: u64,
        #[case] max: u64,
        #[case] want: std::result::Result<u64, u64>,
    ) {
        let got = mul(a, b, Limit::DecodePixels, max).map_err(|e| match e {
            Error::LimitExceeded {
                limit: Limit::DecodePixels,
                value,
                max: m,
            } if m == max => value,
            other => panic!("{other:?}"),
        });
        assert_eq!(got, want);
    }
}
