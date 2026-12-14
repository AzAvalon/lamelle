//! Grey to RGB, in plain loops over pre-sized output that the compiler vectorises.

use crate::core::simd::gray8_to_rgb8;

/// Writes each sample of `src`, xor `flip` (255 inverts, 0 keeps), three times into `out`: as
/// many pixels as both hold ([`gray8_to_rgb8`], AVX2 on a baseline build when the CPU has it).
pub(super) fn gray_to_rgb(src: &[u8], flip: u8, out: &mut [u8]) {
    gray8_to_rgb8(src, flip, out);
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

/// Best of 30 runs of `f`, in microseconds: the codec loops' A/B timing, `cargo test --release
/// -- --ignored --nocapture`.
#[cfg(test)]
pub(super) fn best_us(mut f: impl FnMut()) -> f64 {
    let mut best = f64::MAX;
    for _ in 0..30 {
        let t = std::time::Instant::now();
        for _ in 0..20 {
            f();
        }
        best = best.min(t.elapsed().as_secs_f64() * 1e6 / 20.0);
    }
    best
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;

    use super::*;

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

    /// Every length up to 64 and a few odd ones, plain and inverted: the former `flat_map`.
    #[test]
    fn gray_to_rgb_matches_flat_map() {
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

    /// Every length up to 64 and odd ones around the block size, every shift: the former chain.
    #[test]
    fn wide_gray_to_rgb8_matches_chain() {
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

    /// Old chain against the new loop on a 512 x 512 tile, the output zero-filled as in use.
    /// Run, not asserted.
    #[test]
    #[ignore = "timing"]
    fn timing() {
        let n = 512 * 512;
        let g: Vec<u8> = (0..n).map(|i| (i * 7) as u8).collect();
        let w = wide_src(n);
        let mut o = vec![0u8; n * 3];
        let t = best_us(|| {
            o.clear();
            o.extend(black_box(&g).iter().flat_map(|&v| [v; 3]));
        });
        let u = best_us(|| {
            o.clear();
            o.resize(n * 3, 0);
            gray_to_rgb(black_box(&g), 0, &mut o);
        });
        println!("gray8->rgb old {t:.1} new {u:.1} us");
        let t = best_us(|| {
            o.clear();
            o.extend(
                black_box(&w)
                    .iter()
                    .flat_map(|&v| [(v >> 4).min(255) as u8; 3]),
            );
        });
        let u = best_us(|| {
            o.clear();
            o.resize(n * 3, 0);
            wide_gray_to_rgb8(black_box(&w), 4, &mut o);
        });
        println!("wide grey->rgb old {t:.1} new {u:.1} us");
    }
}
