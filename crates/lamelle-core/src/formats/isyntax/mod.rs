//! Philips iSyntax (v1 `.isyntax`, v2 `.i2syntax`): wavelet pyramid of Hulsken-coded 128x128
//! codeblocks. Level `s` is one LeGall 5/3 synthesis step from the LL of level `s+1` (itself
//! synthesized) and the H codeblocks of level `s`. A read synthesizes its region only, from the
//! top scale down, through the windows of coefficients it depends on (`pyramid`). Decoded
//! codeblocks go through the core's cache, so concurrent reads decode each one once.
//!
//! Geometry is the Philips SDK one: per-level valid range, integer placement of 256x256 tiles,
//! no resampling. Format details: `specs/isyntax.md`.

mod codeblocks;
mod driver;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod edges;
mod envelopes;
mod header;
mod hulsken;
mod pyramid;
mod reader;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
#[cfg(test)]
mod testutil;
mod wavelet;

pub(super) use driver::Isyntax;
