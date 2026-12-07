//! Fixed-width little-endian fields of byte slices, `None` past the end.

macro_rules! field {
    ($($name:ident: $t:ty;)*) => {$(
        /// The value at byte `p` of `b`, `None` when it does not fit.
        pub(crate) fn $name(b: &[u8], p: usize) -> Option<$t> {
            let end = p.checked_add(size_of::<$t>())?;
            let bytes = b.get(p..end)?.try_into().ok()?;
            Some(<$t>::from_le_bytes(bytes))
        }
    )*};
}

field! {
    le_u16: u16;
    le_u32: u32;
    le_u64: u64;
    le_i32: i32;
    le_i64: i64;
    le_f64: f64;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_inside_and_past_the_end() {
        let b = [1, 0, 0, 0, 2, 0, 0, 0, 3];
        assert_eq!(le_u32(&b, 0), Some(1));
        assert_eq!(le_u64(&b, 0), Some(2 << 32 | 1));
        assert_eq!(le_u16(&b, 8), None);
        assert_eq!(le_u64(&b, 2), None);
        assert_eq!(le_u32(&b, usize::MAX), None);
        assert_eq!(le_i32(&[0xff; 4], 0), Some(-1));
        assert_eq!(le_i64(&b, 2), None);
        assert_eq!(le_f64(&0.5f64.to_le_bytes(), 0), Some(0.5));
    }
}
