//! The loops, and on x86-64 the choice of their AVX2 build at run time. The one file of the
//! module that names the CPU architecture (invariant I11); browser builds take the portable loop.

/// Writes the pixels of `src`, three bytes each, blue first, into `dst` with red first: as many
/// whole pixels as both hold.
///
/// A plain loop the compiler vectorises with byte shuffles, which SSE2 (all an x86-64 build for
/// a baseline CPU may use) lacks: on x86-64 without AVX2 at build time, the loop's AVX2 build is
/// taken when the CPU has AVX2. Uncompressed images (MIRAX BMP, CZI BGR24) spent half of a read
/// in the SSE2 loop; the AVX2 loop takes a third of its time. Same bytes either way.
pub fn bgr8_to_rgb8(src: &[u8], dst: &mut [u8]) {
    #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2, checked on the line above
        #[allow(unsafe_code)]
        unsafe {
            bgr8_to_rgb8_avx2(src, dst);
        }
        return;
    }
    bgr8_to_rgb8_any(src, dst);
}

/// The loop compiled with AVX2.
#[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
#[target_feature(enable = "avx2")]
fn bgr8_to_rgb8_avx2(src: &[u8], dst: &mut [u8]) {
    bgr8_to_rgb8_any(src, dst);
}

/// The loop, inlined into each build of it.
#[inline(always)]
fn bgr8_to_rgb8_any(src: &[u8], dst: &mut [u8]) {
    for (o, &[b, g, r]) in dst
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<3>().0)
    {
        *o = [r, g, b];
    }
}

/// Writes the pixels of `src`, three little-endian 16-bit samples each, blue first, into `dst`
/// as 8-bit RGB: the high byte of each sample, red first. As many whole pixels as both hold.
///
/// On AArch64, NEON: two 3-way byte loads take 16 pixels (96 bytes), the high bytes are the
/// even or odd lanes of each, and one 3-way store writes them. The plain loop reads bytes 6
/// apart, which NEON's 2- to 4-way loads cannot: the compiler loaded each byte into its lane
/// one by one, no faster than the former scalar loop. On x86-64 the plain loop vectorises with
/// byte shuffles.
pub fn bgr48_to_rgb8(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    let (src, dst) = bgr48_to_rgb8_neon(src, dst);
    bgr48_to_rgb8_any(src, dst);
}

/// The 16-pixel blocks, then what is left of `src` and of `dst` for the plain loop.
#[cfg(target_arch = "aarch64")]
fn bgr48_to_rgb8_neon<'a, 'b>(src: &'a [u8], dst: &'b mut [u8]) -> (&'a [u8], &'b mut [u8]) {
    use std::arch::aarch64::{uint8x16x3_t, vld3q_u8, vst3q_u8, vuzp1q_u8, vuzp2q_u8};
    let (s, _) = src.as_chunks::<96>();
    let (d, _) = dst.as_chunks_mut::<48>();
    let n = s.len().min(d.len());
    for (d, s) in d.iter_mut().zip(s) {
        // lane j of load k holds byte 3j + k: blue's high byte (6i + 1) is lane 2i of the
        // second, green's (6i + 3) lane 2i + 1 of the first, red's (6i + 5) lane 2i + 1 of the
        // third
        // SAFETY: NEON is part of every AArch64 CPU; the loads read the 96 bytes of `s`, the
        // store writes the 48 of `d`, byte loads and stores have no alignment
        #[allow(unsafe_code)]
        unsafe {
            let a = vld3q_u8(s.as_ptr());
            let b = vld3q_u8(s.as_ptr().add(48));
            let rgb = uint8x16x3_t(
                vuzp2q_u8(a.2, b.2),
                vuzp2q_u8(a.0, b.0),
                vuzp1q_u8(a.1, b.1),
            );
            vst3q_u8(d.as_mut_ptr(), rgb);
        }
    }
    (&src[n * 96..], &mut dst[n * 48..])
}

/// The plain loop: the tail of the NEON one, all of it elsewhere.
#[inline(always)]
fn bgr48_to_rgb8_any(src: &[u8], dst: &mut [u8]) {
    for (o, p) in dst
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<6>().0)
    {
        *o = [p[5], p[3], p[1]];
    }
}

/// Writes the pixels of `src`, three bytes each, red first, into `dst` with an opaque alpha:
/// red first when `BGRA` is false, blue first when it is true. As many whole pixels as both
/// hold. The same dispatch as [`bgr8_to_rgb8`]: the byte shuffles are AVX2's, so a build for a
/// baseline x86-64 CPU takes the loop's AVX2 build when the CPU has it.
#[inline]
pub fn rgb8_to_rgba8<const BGRA: bool>(src: &[u8], dst: &mut [u8]) {
    #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2, checked on the line above
        #[allow(unsafe_code)]
        unsafe {
            rgb8_to_rgba8_avx2::<BGRA>(src, dst);
        }
        return;
    }
    rgb8_to_rgba8_any::<BGRA>(src, dst);
}

/// The loop compiled with AVX2.
#[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
#[target_feature(enable = "avx2")]
fn rgb8_to_rgba8_avx2<const BGRA: bool>(src: &[u8], dst: &mut [u8]) {
    rgb8_to_rgba8_any::<BGRA>(src, dst);
}

/// The loop, inlined into each build of it.
#[inline(always)]
fn rgb8_to_rgba8_any<const BGRA: bool>(src: &[u8], dst: &mut [u8]) {
    for (o, &[r, g, b]) in dst
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<3>().0)
    {
        *o = if BGRA { [b, g, r, 255] } else { [r, g, b, 255] };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every length up to a few vectors, every byte value: the dispatched loop (AVX2 on a CPU
    /// that has it) and the portable one write the same bytes, and the bytes swap R and B.
    #[test]
    fn bgr_to_rgb_every_length() {
        let src: Vec<u8> = (0..300u32).map(|i| (i * 7 + 3) as u8).collect();
        for n in 0..=100 {
            let s = &src[..n * 3];
            let mut fast = vec![0u8; n * 3];
            let mut plain = vec![0u8; n * 3];
            bgr8_to_rgb8(s, &mut fast);
            bgr8_to_rgb8_any(s, &mut plain);
            let want: Vec<u8> = s
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[b, g, r]| [r, g, b])
                .collect();
            assert_eq!(fast, want, "{n} pixels");
            assert_eq!(plain, want, "{n} pixels");
        }
    }

    /// `dst` shorter or longer than `src`: as many whole pixels as both hold, the rest of `dst`
    /// untouched.
    #[test]
    fn bgr_to_rgb_shorter_side_wins() {
        let mut dst = [9u8; 8];
        bgr8_to_rgb8(&[1, 2, 3], &mut dst);
        assert_eq!(dst, [3, 2, 1, 9, 9, 9, 9, 9]);
        let mut dst = [9u8; 3];
        bgr8_to_rgb8(&[1, 2, 3, 4, 5, 6, 7], &mut dst);
        assert_eq!(dst, [3, 2, 1]);
    }

    /// Every pixel count up to a few blocks of 16, with a byte or a pixel more or less on
    /// either side: the dispatched loop (NEON on AArch64) and the portable one write the high
    /// bytes, red first, and leave the rest of `dst` untouched.
    #[test]
    fn bgr48_to_rgb_every_length() {
        let src: Vec<u8> = (0..1000u32).map(|i| (i * 131 + 17) as u8).collect();
        for n in 0..=100 {
            for (extra_src, extra_dst) in [(0, 0), (5, 0), (0, 2), (6, 0), (0, 3), (11, 4)] {
                let s = &src[..n * 6 + extra_src];
                let px = (s.len() / 6).min((n * 3 + extra_dst) / 3);
                let want: Vec<u8> = s.as_chunks::<6>().0[..px]
                    .iter()
                    .flat_map(|p| [p[5], p[3], p[1]])
                    .collect();
                let mut fast = vec![9u8; n * 3 + extra_dst];
                let mut plain = fast.clone();
                bgr48_to_rgb8(s, &mut fast);
                bgr48_to_rgb8_any(s, &mut plain);
                assert_eq!(
                    &fast[..px * 3],
                    &want[..],
                    "{n} pixels {extra_src} {extra_dst}"
                );
                assert_eq!(fast, plain, "{n} pixels {extra_src} {extra_dst}");
                assert!(fast[px * 3..].iter().all(|&v| v == 9));
            }
        }
        // the extremes of a sample: 0, 0x00ff, 0xff00, 0xffff
        let edge: Vec<u8> = [0u16, 0x00ff, 0xff00, 0xffff, 0x0100, 0x80ff]
            .iter()
            .cycle()
            .take(3 * 40)
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut fast = vec![0u8; 120];
        let mut plain = vec![0u8; 120];
        bgr48_to_rgb8(&edge, &mut fast);
        bgr48_to_rgb8_any(&edge, &mut plain);
        assert_eq!(fast, plain);
    }

    /// Every length up to a few vectors: the dispatched loop and the portable one write what
    /// the former `rgb8_to` loop wrote, for RGBA and for BGRA.
    #[test]
    fn rgb_to_rgba_every_length() {
        let src: Vec<u8> = (0..300u32).map(|i| (i * 7 + 3) as u8).collect();
        for n in 0..=100 {
            let s = &src[..n * 3];
            let want = |bgra: bool| -> Vec<u8> {
                s.as_chunks::<3>()
                    .0
                    .iter()
                    .flat_map(|&[r, g, b]| if bgra { [b, g, r, 255] } else { [r, g, b, 255] })
                    .collect()
            };
            let (mut a, mut b) = (vec![0u8; n * 4], vec![0u8; n * 4]);
            rgb8_to_rgba8::<false>(s, &mut a);
            rgb8_to_rgba8_any::<false>(s, &mut b);
            assert_eq!((&a, &b), (&want(false), &want(false)), "RGBA {n}");
            rgb8_to_rgba8::<true>(s, &mut a);
            rgb8_to_rgba8_any::<true>(s, &mut b);
            assert_eq!((&a, &b), (&want(true), &want(true)), "BGRA {n}");
        }
    }
}
