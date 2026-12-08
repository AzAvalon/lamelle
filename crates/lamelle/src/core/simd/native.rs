//! The loops, and on x86-64 the choice of their AVX2 build at run time. The one file of the
//! module that names the CPU architecture (invariant I11); browser builds take the portable loop.

#[cfg(feature = "turbojpeg")]
use std::mem::MaybeUninit;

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

/// Writes the samples of three planes, `r`, `g` and `b`, as pixels of three bytes to the start
/// of `dst`: as many whole pixels as all four hold. Returns the bytes written, all initialised.
///
/// `dst` may be a vector's spare capacity: the pixels are written once, nothing zeroed first.
/// A plain loop the compiler vectorises with byte shuffles; on x86-64 without AVX2 at build
/// time, its AVX2 build is taken when the CPU has AVX2, as for [`bgr8_to_rgb8`]. For the
/// libjpeg-turbo back-end's RGB-coded streams.
#[cfg(feature = "turbojpeg")]
pub fn planes_to_rgb8(r: &[u8], g: &[u8], b: &[u8], dst: &mut [MaybeUninit<u8>]) -> usize {
    #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2, checked on the line above
        #[allow(unsafe_code)]
        return unsafe { planes_to_rgb8_avx2(r, g, b, dst) };
    }
    planes_to_rgb8_any(r, g, b, dst)
}

/// The loop compiled with AVX2.
#[cfg(all(
    feature = "turbojpeg",
    target_arch = "x86_64",
    not(target_feature = "avx2")
))]
#[target_feature(enable = "avx2")]
fn planes_to_rgb8_avx2(r: &[u8], g: &[u8], b: &[u8], dst: &mut [MaybeUninit<u8>]) -> usize {
    planes_to_rgb8_any(r, g, b, dst)
}

/// The loop, inlined into each build of it.
#[cfg(feature = "turbojpeg")]
#[inline(always)]
fn planes_to_rgb8_any(r: &[u8], g: &[u8], b: &[u8], dst: &mut [MaybeUninit<u8>]) -> usize {
    let n = r.len().min(g.len()).min(b.len()).min(dst.len() / 3);
    let (r, g, b) = (&r[..n], &g[..n], &b[..n]);
    let dst = &mut dst.as_chunks_mut::<3>().0[..n];
    for i in 0..n {
        dst[i] = [
            MaybeUninit::new(r[i]),
            MaybeUninit::new(g[i]),
            MaybeUninit::new(b[i]),
        ];
    }
    n * 3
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

    /// A byte the test initialised itself.
    #[cfg(feature = "turbojpeg")]
    fn unsafe_free(v: MaybeUninit<u8>) -> u8 {
        // SAFETY: every byte of the test buffers is initialised before the call
        #[allow(unsafe_code)]
        unsafe {
            v.assume_init()
        }
    }

    /// Every length up to a few vectors: the dispatched loop and the portable one interleave the
    /// planes, and stop at the shortest of them.
    #[cfg(feature = "turbojpeg")]
    #[test]
    fn planes_to_rgb_every_length() {
        let p = |k: u32| -> Vec<u8> { (0..200u32).map(|i| (i * 7 + k) as u8).collect() };
        let (r, g, b) = (p(1), p(50), p(99));
        for n in 0..=150 {
            let want: Vec<u8> = (0..n).flat_map(|i| [r[i], g[i], b[i]]).collect();
            for f in [planes_to_rgb8, planes_to_rgb8_any] {
                let mut dst = vec![MaybeUninit::new(7u8); n * 3 + 2];
                assert_eq!(f(&r[..n], &g[..n], &b[..n], &mut dst), n * 3);
                let got: Vec<u8> = dst.iter().map(|v| unsafe_free(*v)).collect();
                assert_eq!(got[..n * 3], want[..], "{n} pixels");
                assert_eq!(got[n * 3..], [7, 7], "{n} pixels: past the end untouched");
            }
        }
        let mut dst = [MaybeUninit::new(9u8); 7];
        assert_eq!(planes_to_rgb8(&[1, 4], &[2, 5, 8], &[3, 6], &mut dst), 6);
        let got: Vec<u8> = dst.iter().map(|v| unsafe_free(*v)).collect();
        assert_eq!(got, [1, 2, 3, 4, 5, 6, 9]);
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
}
