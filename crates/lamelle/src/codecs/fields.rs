//! Fixed-width fields read at a byte offset of a stream header.

/// The `N` bytes at `at` of `b`, `None` past its end.
#[inline]
fn array_at<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    // the bounded range compiles to one compare, as `b[at..at + N]` (`get(at..)` takes two)
    b.get(at..at.checked_add(N)?)?.first_chunk().copied()
}

/// Readers of one fixed-width field at a byte offset: `None` when it runs past the end of the
/// slice, so a short buffer is an error of the format, never a panic.
macro_rules! field_readers {
    ($($name:ident: $t:ty, $from:ident;)*) => {$(
        #[doc = concat!("The `", stringify!($t), "` at byte `at` of `b` (`", stringify!($from), "`).")]
        #[inline]
        pub(crate) fn $name(b: &[u8], at: usize) -> Option<$t> {
            array_at(b, at).map(<$t>::$from)
        }
    )*};
}

field_readers! {
    le_u16: u16, from_le_bytes;
    le_u32: u32, from_le_bytes;
    le_i32: i32, from_le_bytes;
    be_u32: u32, from_be_bytes;
    be_u64: u64, from_be_bytes;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_past_the_end_are_none() {
        let b = [1, 0, 0, 0, 0, 0, 0, 0x80, 0x02];
        assert_eq!(le_u32(&b, 0), Some(1));
        assert_eq!(be_u32(&b, 5), Some(0x8002));
        assert_eq!(le_u16(&b, 8), None);
        assert_eq!(le_i32(&b, 6), None);
        assert_eq!(be_u64(&b, 1), Some(0x8002));
        assert_eq!(le_u32(&b, usize::MAX), None);
    }
}
