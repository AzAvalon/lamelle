//! Grey, separate planes and extra samples to RGB, in plain loops over pre-sized output that the
//! compiler vectorises.

use crate::core::simd::{gray8_to_rgb8, planes8_to_rgb8, rgba8_to_rgb8};

/// Writes each sample of `src`, xor `flip` (255 inverts, 0 keeps), three times into `out`: as
/// many pixels as both hold ([`gray8_to_rgb8`], AVX2 on a baseline build when the CPU has it).
pub(super) fn gray_to_rgb(src: &[u8], flip: u8, out: &mut [u8]) {
    gray8_to_rgb8(src, flip, out);
}

/// The grey samples of `src` as RGB pixels ([`gray_to_rgb`]).
pub(super) fn gray_pixels(src: &[u8], flip: u8) -> Vec<u8> {
    let mut out = vec![0u8; src.len() * 3];
    gray_to_rgb(src, flip, &mut out);
    out
}

/// Each sample of `src` shifted down by `shift`, capped at 255, three times into `out`: as many
/// pixels as both hold. A block of the 8-bit samples is made, then spread: one pass over the
/// output with the shift inside is slower than the iterator chain it replaces.
pub(super) fn wide_gray_to_rgb8(src: &[u16], shift: u32, out: &mut [u8]) {
    let mut grey = [0u8; 256];
    for (s, o) in src.chunks(256).zip(out.chunks_mut(256 * 3)) {
        let g = &mut grey[..s.len()];
        for (g, &v) in g.iter_mut().zip(s) {
            *g = (v >> shift).min(255) as u8;
        }
        gray_to_rgb(g, 0, o);
    }
}

/// The first three of every `n` (4 or more) samples: RGB of RGBA and of what follows it.
pub(super) fn drop_extra_samples(raw: &[u8], n: usize) -> Vec<u8> {
    let mut out = vec![0u8; raw.len() / n * 3];
    if n == 4 {
        rgba8_to_rgb8(raw, &mut out);
    } else {
        for (o, p) in out
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(raw.chunks_exact(n))
        {
            o.copy_from_slice(&p[..3]);
        }
    }
    out
}

/// Three planes of a component each into RGB.
pub(super) fn interleave(r: &[u8], g: &[u8], b: &[u8]) -> Vec<u8> {
    let n = r.len().min(g.len()).min(b.len());
    let mut out = vec![0u8; n * 3];
    planes8_to_rgb8(r, g, b, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_rng::Rng;

    fn wide_src(n: usize) -> Vec<u16> {
        // edges first, then a spread
        let edge = [0u16, 1, 255, 256, 4095, 4096, 32767, 32768, 65534, 65535];
        (0..n)
            .map(|i| {
                if i < edge.len() {
                    edge[i]
                } else {
                    (i as u32 * 40503 + 7) as u16
                }
            })
            .collect()
    }

    /// Every length up to 64 and a few odd ones, plain and inverted.
    #[test]
    fn each_grey_is_written_three_times() {
        let src: Vec<u8> = (0..300u32).map(|i| (i * 37 + 11) as u8).collect();
        for n in (0..=64).chain([127, 255, 299]) {
            for flip in [0u8, 255] {
                let want: Vec<u8> = src[..n]
                    .iter()
                    .flat_map(|&v| {
                        let v = if flip == 255 { 255 - v } else { v };
                        [v, v, v]
                    })
                    .collect();
                let mut got = vec![0u8; n * 3];
                gray_to_rgb(&src[..n], flip, &mut got);
                assert_eq!(got, want, "{n} samples, flip {flip}");
            }
        }
    }

    /// Every length up to 64 and odd ones around the block size, every shift.
    #[test]
    fn each_wide_grey_is_shifted_and_written_three_times() {
        for n in (0..=64).chain([127, 255, 256, 257, 301, 600]) {
            let src = wide_src(n);
            for shift in 0..=8u32 {
                let want: Vec<u8> = src
                    .iter()
                    .flat_map(|&v| [(v >> shift).min(255) as u8; 3])
                    .collect();
                let mut got = vec![0u8; n * 3];
                wide_gray_to_rgb8(&src, shift, &mut got);
                assert_eq!(got, want, "{n} samples, shift {shift}");
            }
        }
    }

    /// The alpha (or extra samples) dropped, for pixel counts 0 to 64.
    #[test]
    fn the_first_three_samples_are_kept() {
        let mut rng = Rng::new(7);
        let raw: Vec<u8> = (0..70 * 7).map(|_| rng.next_u64() as u8).collect();
        for n in 4..=7 {
            for px in (0..=64).chain([127, 255]) {
                let r = &raw[..(px * n + 2).min(raw.len())];
                let want: Vec<u8> = r.chunks_exact(n).flat_map(|p| p[..3].to_vec()).collect();
                assert_eq!(drop_extra_samples(r, n), want, "{px} pixels of {n}");
            }
        }
    }
}
