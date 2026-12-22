//! Byte capacities and limits.

use std::fmt;

/// An exact number of bytes: a cache capacity, a budget or a limit. `ByteSize::mib(1)` is
/// 1,048,576 bytes.
///
/// A bare integer is refused, so its unit is never in doubt:
///
/// ```compile_fail
/// # use lamelle_core::ByteSize;
/// let size: ByteSize = 512;
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize(u64);

impl ByteSize {
    /// Zero bytes: turns a cache off where the setting allows it.
    pub const ZERO: ByteSize = ByteSize(0);

    /// A size in bytes.
    #[must_use]
    pub const fn bytes(bytes: u64) -> Self {
        Self(bytes)
    }

    /// A size in whole kibibytes (1,024 bytes).
    #[must_use]
    pub const fn kib(kib: u32) -> Self {
        Self((kib as u64) << 10)
    }

    /// A size in whole mebibytes (1,048,576 bytes).
    #[must_use]
    pub const fn mib(mib: u32) -> Self {
        Self((mib as u64) << 20)
    }

    /// A size in whole gibibytes (1,073,741,824 bytes).
    #[must_use]
    pub const fn gib(gib: u32) -> Self {
        Self((gib as u64) << 30)
    }

    /// The exact number of bytes.
    #[must_use]
    pub const fn as_bytes(self) -> u64 {
        self.0
    }
}

impl From<ByteSize> for u64 {
    fn from(size: ByteSize) -> u64 {
        size.0
    }
}

impl fmt::Display for ByteSize {
    /// The size in the largest binary unit that divides it exactly: `512 MiB`, `1 GiB`,
    /// `1000 B`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [(u32, &str); 3] = [(30, "GiB"), (20, "MiB"), (10, "KiB")];
        let n = self.0;
        for (shift, unit) in UNITS {
            if n != 0 && n.trailing_zeros() >= shift {
                return write!(f, "{} {unit}", n >> shift);
            }
        }
        write!(f, "{n} B")
    }
}

#[cfg(test)]
mod tests {
    use super::ByteSize;

    #[test]
    fn units_are_binary_and_exact() {
        assert_eq!(ByteSize::kib(1).as_bytes(), 1024);
        assert_eq!(ByteSize::mib(1).as_bytes(), 1 << 20);
        assert_eq!(
            ByteSize::gib(u32::MAX).as_bytes(),
            u64::from(u32::MAX) << 30
        );
        assert_eq!(u64::from(ByteSize::bytes(7)), 7);
        assert_eq!(ByteSize::default(), ByteSize::ZERO);
    }

    #[test]
    fn display_picks_the_largest_exact_unit() {
        assert_eq!(ByteSize::gib(1).to_string(), "1 GiB");
        assert_eq!(ByteSize::mib(1536).to_string(), "1536 MiB");
        assert_eq!(ByteSize::kib(64).to_string(), "64 KiB");
        assert_eq!(ByteSize::bytes(1000).to_string(), "1000 B");
        assert_eq!(ByteSize::ZERO.to_string(), "0 B");
    }
}
