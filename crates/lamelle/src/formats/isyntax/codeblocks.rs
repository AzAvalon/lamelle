//! The units of the iSyntax pyramid: 128x128 codeblocks, 256x256 tiles, the codeblocks of each
//! tile, and the coordinates they are found by.

/// Side of a codeblock: coefficients per tile and band, on each axis.
pub(super) const B: usize = 128;
/// Side of a tile, in samples.
pub(super) const T: usize = 256;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Cb {
    pub(super) offset: u64,
    pub(super) size: u32,
}

/// Codeblocks of one tile: H per colour, and LL per colour at the top scale.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TileCbs {
    pub(super) h: [Option<Cb>; 3],
    pub(super) ll: [Option<Cb>; 3],
}

pub(super) fn tkey(s: u32, x: i64, y: i64) -> u64 {
    u64::from(s) << 56 | (y as u64 & 0xff_ffff) << 28 | (x as u64 & 0xfff_ffff)
}

pub(super) fn first_valid_coef(s: u32) -> i64 {
    (3i64 << s) - 2
}

pub(super) fn div_trunc(a: i64, b: i64) -> i64 {
    a / b
}
