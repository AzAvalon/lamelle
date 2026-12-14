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
/// byte shuffles: AVX2's, taken at run time on a baseline build as in [`bgr8_to_rgb8`] (its SSE2
/// loop was slower than the scalar one it replaced).
pub fn bgr48_to_rgb8(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    let (src, dst) = bgr48_to_rgb8_neon(src, dst);
    #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2, checked on the line above
        #[allow(unsafe_code)]
        unsafe {
            bgr48_to_rgb8_avx2(src, dst);
        }
        return;
    }
    bgr48_to_rgb8_any(src, dst);
}

/// The plain loop compiled with AVX2.
#[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
#[target_feature(enable = "avx2")]
fn bgr48_to_rgb8_avx2(src: &[u8], dst: &mut [u8]) {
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
        #[allow(
            unsafe_code,
            clippy::multiple_unsafe_ops_per_block,
            reason = "two loads, the lane picks and a store of one 16-pixel block"
        )]
        // SAFETY: NEON is part of every AArch64 CPU; the loads read the 96 bytes of `s`, the
        // store writes the 48 of `d`, byte loads and stores have no alignment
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

/// A plain loop the compiler vectorises with byte shuffles, and on x86-64 without AVX2 at build
/// time (the Python wheel) its AVX2 build, taken when the CPU has AVX2: SSE2 has no byte
/// shuffle, and its loop is slower than the scalar code these loops replaced. The pattern of
/// [`bgr8_to_rgb8`].
macro_rules! shuffle_loop {
    ($(#[$doc:meta])* pub fn $name:ident($($a:ident: $t:ty),* $(,)?) $body:block) => {
        $(#[$doc])*
        pub fn $name($($a: $t),*) {
            #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
            if std::arch::is_x86_feature_detected!("avx2") {
                #[target_feature(enable = "avx2")]
                fn avx2($($a: $t),*) {
                    any($($a),*);
                }
                // SAFETY: the CPU has AVX2, checked on the line above
                #[allow(unsafe_code)]
                unsafe {
                    avx2($($a),*);
                }
                return;
            }
            any($($a),*);

            #[inline(always)]
            fn any($($a: $t),*) $body
        }
    };
}

shuffle_loop! {
    /// Each sample of `src`, xor `flip` (255 inverts, 0 keeps), three times into `dst`: as many
    /// pixels as both hold.
    pub fn gray8_to_rgb8(src: &[u8], flip: u8, dst: &mut [u8]) {
        for (o, &v) in dst.as_chunks_mut::<3>().0.iter_mut().zip(src) {
            let v = v ^ flip;
            *o = [v, v, v];
        }
    }
}

shuffle_loop! {
    /// Grey and alpha pairs of `src` as RGB into `dst`, the alpha left out: as many pixels as
    /// both hold.
    pub fn gray_alpha8_to_rgb8(src: &[u8], dst: &mut [u8]) {
        for (o, &[v, _]) in dst.as_chunks_mut::<3>().0.iter_mut().zip(src.as_chunks::<2>().0) {
            *o = [v, v, v];
        }
    }
}

shuffle_loop! {
    /// RGBA pixels of `src` as RGB into `dst`, the alpha left out: as many pixels as both hold.
    pub fn rgba8_to_rgb8(src: &[u8], dst: &mut [u8]) {
        for (o, p) in dst.as_chunks_mut::<3>().0.iter_mut().zip(src.as_chunks::<4>().0) {
            *o = [p[0], p[1], p[2]];
        }
    }
}

shuffle_loop! {
    /// Three planes, one byte per pixel each, as RGB into `dst`: as many pixels as all hold.
    pub fn planes8_to_rgb8(r: &[u8], g: &[u8], b: &[u8], dst: &mut [u8]) {
        for (((o, &r), &g), &b) in dst.as_chunks_mut::<3>().0.iter_mut().zip(r).zip(g).zip(b) {
            *o = [r, g, b];
        }
    }
}

/// Undoes TIFF predictor 2 (horizontal differencing) on one row of 8-bit samples, `spp` per
/// pixel: each sample past the first pixel adds the same sample of the pixel before it,
/// wrapping.
///
/// The plain loop is serial (each sample waits for the one `spp` before it) and does not
/// vectorise. For 1 to 4 samples per pixel a 16-byte vector takes whole pixels at a time (15
/// bytes for 3 samples): their running sum in a few shift-and-add steps, which do not wait for
/// the previous vector, then the previous vector's last pixel, repeated in every pixel, added in
/// one step. SSSE3 (its byte shuffle) on x86-64, taken through the AVX2 check of
/// [`bgr8_to_rgb8`] on a baseline build; NEON on AArch64; the plain loop elsewhere and for 5 or
/// more samples. Same bytes either way.
pub fn undo_predictor2_u8(row: &mut [u8], spp: usize) {
    undo_predictor2(row, spp);
}

/// [`undo_predictor2_u8`] on 16-bit samples, in 16-bit lanes (8 per vector, 6 for 3 samples).
pub fn undo_predictor2_u16(row: &mut [u16], spp: usize) {
    undo_predictor2(row, spp);
}

/// The vector loop the CPU has, else the plain one.
#[inline(always)]
fn undo_predictor2<E: Sample>(row: &mut [E], spp: usize) {
    #[cfg(target_arch = "x86_64")]
    if let Some(cpu) = x86::Avx2::detect() {
        #[cfg(target_feature = "avx2")]
        predictor2_blocks(cpu, row, spp);
        // SAFETY: `cpu` exists only when the CPU has AVX2
        #[cfg(not(target_feature = "avx2"))]
        #[allow(unsafe_code)]
        unsafe {
            predictor2_avx2(cpu, row, spp);
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        predictor2_blocks(neon::Neon, row, spp);
        return;
    }
    #[allow(
        unreachable_code,
        reason = "the vector loops return first on x86-64 and AArch64"
    )]
    predictor2_plain(row, spp, spp);
}

/// The vector loops compiled with AVX2.
#[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
#[target_feature(enable = "avx2")]
fn predictor2_avx2<E: Sample>(cpu: x86::Avx2, row: &mut [E], spp: usize) {
    predictor2_blocks(cpu, row, spp);
}

/// A loop per number of samples per pixel, so that the shifts and shuffles are constants.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn predictor2_blocks<C: Vector, E: Sample>(cpu: C, row: &mut [E], spp: usize) {
    match spp {
        1 => predictor2_vector::<C, E, 1>(cpu, row),
        2 => predictor2_vector::<C, E, 2>(cpu, row),
        3 => predictor2_vector::<C, E, 3>(cpu, row),
        4 => predictor2_vector::<C, E, 4>(cpu, row),
        _ => predictor2_plain(row, spp, spp),
    }
}

/// The plain loop from sample `from` on (`spp` or more: the samples before it are decoded).
#[inline(always)]
fn predictor2_plain<E: Sample>(row: &mut [E], spp: usize, from: usize) {
    for i in from..row.len() {
        row[i] = row[i].wrapping_add(row[i - spp]);
    }
}

/// The vector loop for `S` samples per pixel: a vector of `LANES` samples is loaded at every
/// `STEP` (whole pixels), the last sample past `STEP` (3 samples) decoded too and rewritten by
/// the next vector. Each vector is loaded before the previous one is stored over its first
/// sample.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn predictor2_vector<C: Vector, E: Sample, const S: usize>(cpu: C, row: &mut [E]) {
    let lanes = Plan::<E, S>::LANES;
    let step = Plan::<E, S>::STEP;
    let load = |row: &[E], i: usize| row.get(i..i + lanes).map(|s| cpu.load(s));
    // the first pixel in every pixel of a vector: what the first vector adds
    let Some(first) = load(row, 0) else {
        return predictor2_plain(row, S, S);
    };
    let mut carry = cpu.shuffle(first, &Plan::<E, S>::FIRST);
    let (mut i, mut done) = (S, S);
    let mut next = load(row, i);
    while let Some(mut v) = next {
        // the running sum of each sample within the vector
        let mut k = S;
        while k < lanes {
            v = cpu.add::<E>(v, cpu.shift_up(v, k * E::BYTES));
            k *= 2;
        }
        let v = cpu.add::<E>(v, carry);
        next = load(row, i + step);
        cpu.store(&mut row[i..i + lanes], v);
        done = i + lanes;
        carry = cpu.shuffle(v, &Plan::<E, S>::LAST);
        i += step;
    }
    predictor2_plain(row, S, done);
}

/// The constants of the vector loop for `S` samples of type `E` per pixel.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
struct Plan<E, const S: usize>(std::marker::PhantomData<E>);

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
impl<E: Sample, const S: usize> Plan<E, S> {
    /// Samples per vector.
    const LANES: usize = 16 / E::BYTES;
    /// Samples per vector in whole pixels.
    const STEP: usize = Self::LANES - Self::LANES % S;
    /// Byte shuffle: the pixel at sample 0 in every pixel.
    const FIRST: [u8; 16] = Self::repeat(0);
    /// Byte shuffle: the last whole pixel, at sample `STEP - S`, in every pixel.
    const LAST: [u8; 16] = Self::repeat(Self::STEP - S);

    /// Byte `j` of sample `e` takes byte `j` of sample `at + e % S`.
    const fn repeat(at: usize) -> [u8; 16] {
        let mut idx = [0u8; 16];
        let mut j = 0;
        while j < 16 {
            let (e, b) = (j / E::BYTES, j % E::BYTES);
            idx[j] = ((at + e % S) * E::BYTES + b) as u8;
            j += 1;
        }
        idx
    }
}

/// A sample type of the predictor: 8 or 16 bits.
trait Sample: Copy {
    /// Bytes per sample.
    const BYTES: usize;
    fn wrapping_add(self, other: Self) -> Self;
}

impl Sample for u8 {
    const BYTES: usize = 1;
    #[inline(always)]
    fn wrapping_add(self, other: u8) -> u8 {
        u8::wrapping_add(self, other)
    }
}

impl Sample for u16 {
    const BYTES: usize = 2;
    #[inline(always)]
    fn wrapping_add(self, other: u16) -> u16 {
        u16::wrapping_add(self, other)
    }
}

/// The 16-byte vector operations of the predictor loop.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
trait Vector: Copy {
    type V: Copy;
    /// The first 16 bytes of `s` (16 bytes or more).
    fn load<E: Sample>(self, s: &[E]) -> Self::V;
    /// `v` into the first 16 bytes of `d` (16 bytes or more).
    fn store<E: Sample>(self, d: &mut [E], v: Self::V);
    /// Byte `j` takes byte `j - n` (0 below `n`); `n` is one of the loop's shifts.
    fn shift_up(self, v: Self::V, n: usize) -> Self::V;
    /// Lane-wise wrapping sum in lanes of `E`.
    fn add<E: Sample>(self, a: Self::V, b: Self::V) -> Self::V;
    /// Byte `j` takes byte `idx[j]` (below 16).
    fn shuffle(self, v: Self::V, idx: &[u8; 16]) -> Self::V;
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::{
        __m128i, _mm_add_epi8, _mm_add_epi16, _mm_loadu_si128, _mm_shuffle_epi8, _mm_slli_si128,
        _mm_storeu_si128,
    };

    use super::{Sample, Vector};

    /// Proof that the CPU has AVX2 (and so SSSE3, whose byte shuffle the loop uses).
    #[derive(Clone, Copy)]
    pub(super) struct Avx2(());

    impl Avx2 {
        /// `Some` when the CPU has AVX2: always on a build for AVX2, checked at run time on a
        /// baseline one.
        #[inline(always)]
        pub(super) fn detect() -> Option<Avx2> {
            #[cfg(target_feature = "avx2")]
            return Some(Avx2(()));
            #[cfg(not(target_feature = "avx2"))]
            std::arch::is_x86_feature_detected!("avx2").then_some(Avx2(()))
        }
    }

    impl Vector for Avx2 {
        type V = __m128i;

        #[inline(always)]
        fn load<E: Sample>(self, s: &[E]) -> __m128i {
            assert!(size_of_val(s) >= 16);
            // SAFETY: `s` holds 16 bytes or more (checked above); an unaligned load
            #[allow(unsafe_code)]
            unsafe {
                _mm_loadu_si128(s.as_ptr().cast())
            }
        }

        #[inline(always)]
        fn store<E: Sample>(self, d: &mut [E], v: __m128i) {
            assert!(size_of_val(d) >= 16);
            // SAFETY: `d` holds 16 bytes or more (checked above), any bytes are a valid `E`
            // (u8 or u16); an unaligned store
            #[allow(unsafe_code)]
            unsafe {
                _mm_storeu_si128(d.as_mut_ptr().cast(), v);
            }
        }

        #[inline(always)]
        fn shift_up(self, v: __m128i, n: usize) -> __m128i {
            #[allow(
                unsafe_code,
                clippy::multiple_unsafe_ops_per_block,
                reason = "one SSE2 shift per arm, SSE2 is all they need"
            )]
            // SAFETY: SSE2, part of every x86-64 CPU
            unsafe {
                match n {
                    1 => _mm_slli_si128::<1>(v),
                    2 => _mm_slli_si128::<2>(v),
                    3 => _mm_slli_si128::<3>(v),
                    4 => _mm_slli_si128::<4>(v),
                    6 => _mm_slli_si128::<6>(v),
                    8 => _mm_slli_si128::<8>(v),
                    12 => _mm_slli_si128::<12>(v),
                    _ => unreachable!("the predictor shifts by 1, 2, 3, 4, 6, 8 or 12 bytes"),
                }
            }
        }

        #[inline(always)]
        fn add<E: Sample>(self, a: __m128i, b: __m128i) -> __m128i {
            #[allow(
                unsafe_code,
                clippy::multiple_unsafe_ops_per_block,
                reason = "an add in 8- or 16-bit lanes, SSE2 is all they need"
            )]
            // SAFETY: SSE2, part of every x86-64 CPU
            unsafe {
                if E::BYTES == 1 {
                    _mm_add_epi8(a, b)
                } else {
                    _mm_add_epi16(a, b)
                }
            }
        }

        #[inline(always)]
        fn shuffle(self, v: __m128i, idx: &[u8; 16]) -> __m128i {
            let idx = self.load(idx);
            // SAFETY: `self` exists only when the CPU has AVX2, which includes SSSE3
            #[allow(unsafe_code)]
            unsafe {
                _mm_shuffle_epi8(v, idx)
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use std::arch::aarch64::{
        uint8x16_t, vaddq_u8, vaddq_u16, vdupq_n_u8, vextq_u8, vld1q_u8, vqtbl1q_u8,
        vreinterpretq_u8_u16, vreinterpretq_u16_u8, vst1q_u8,
    };

    use super::{Sample, Vector};

    /// NEON, part of every AArch64 CPU.
    #[derive(Clone, Copy)]
    pub(super) struct Neon;

    impl Vector for Neon {
        type V = uint8x16_t;

        #[inline(always)]
        fn load<E: Sample>(self, s: &[E]) -> uint8x16_t {
            assert!(size_of_val(s) >= 16);
            // SAFETY: `s` holds 16 bytes or more (checked above); byte loads have no alignment
            #[allow(unsafe_code)]
            unsafe {
                vld1q_u8(s.as_ptr().cast())
            }
        }

        #[inline(always)]
        fn store<E: Sample>(self, d: &mut [E], v: uint8x16_t) {
            assert!(size_of_val(d) >= 16);
            // SAFETY: `d` holds 16 bytes or more (checked above), any bytes are a valid `E`
            // (u8 or u16); byte stores have no alignment
            #[allow(unsafe_code)]
            unsafe {
                vst1q_u8(d.as_mut_ptr().cast(), v);
            }
        }

        #[inline(always)]
        fn shift_up(self, v: uint8x16_t, n: usize) -> uint8x16_t {
            // the last 16 - n bytes of zero, then the first n of `v`
            #[allow(
                unsafe_code,
                clippy::multiple_unsafe_ops_per_block,
                reason = "one NEON operation per shift, NEON is all they need"
            )]
            // SAFETY: NEON is part of every AArch64 CPU
            unsafe {
                let z = vdupq_n_u8(0);
                match n {
                    1 => vextq_u8::<15>(z, v),
                    2 => vextq_u8::<14>(z, v),
                    3 => vextq_u8::<13>(z, v),
                    4 => vextq_u8::<12>(z, v),
                    6 => vextq_u8::<10>(z, v),
                    8 => vextq_u8::<8>(z, v),
                    12 => vextq_u8::<4>(z, v),
                    _ => unreachable!("the predictor shifts by 1, 2, 3, 4, 6, 8 or 12 bytes"),
                }
            }
        }

        #[inline(always)]
        fn add<E: Sample>(self, a: uint8x16_t, b: uint8x16_t) -> uint8x16_t {
            #[allow(
                unsafe_code,
                clippy::multiple_unsafe_ops_per_block,
                reason = "an add in 8- or 16-bit lanes, NEON is all they need"
            )]
            // SAFETY: NEON is part of every AArch64 CPU
            unsafe {
                if E::BYTES == 1 {
                    vaddq_u8(a, b)
                } else {
                    vreinterpretq_u8_u16(vaddq_u16(
                        vreinterpretq_u16_u8(a),
                        vreinterpretq_u16_u8(b),
                    ))
                }
            }
        }

        #[inline(always)]
        fn shuffle(self, v: uint8x16_t, idx: &[u8; 16]) -> uint8x16_t {
            let idx = self.load(idx);
            // SAFETY: NEON is part of every AArch64 CPU
            #[allow(unsafe_code)]
            unsafe {
                vqtbl1q_u8(v, idx)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;

    use super::*;
    use crate::core::test_rng::Rng;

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

    /// Every length up to a few vectors: the dispatched loops (AVX2 on a baseline build when
    /// the CPU has it) write what the per-pixel definitions give, `dst` longer or shorter too.
    #[test]
    fn shuffle_loops_every_length() {
        let mut rng = Rng::new(0x5a5a);
        let src: Vec<u8> = (0..1300).map(|_| rng.next_u64() as u8).collect();
        for n in (0..=100).chain([255, 256, 257, 300]) {
            for extra in [0usize, 1, 3] {
                let s = &src[..n];
                let mut got = vec![9u8; n * 3 + extra];
                gray8_to_rgb8(s, 255, &mut got);
                let want: Vec<u8> = s.iter().flat_map(|&v| [!v; 3]).collect();
                assert_eq!(&got[..n * 3], &want[..], "grey {n}");
                assert!(got[n * 3..].iter().all(|&v| v == 9));

                let s = &src[..n * 2 + extra];
                let mut got = vec![9u8; n * 3];
                gray_alpha8_to_rgb8(s, &mut got);
                let want: Vec<u8> = s.as_chunks::<2>().0[..n]
                    .iter()
                    .flat_map(|&[v, _]| [v; 3])
                    .collect();
                assert_eq!(got, want, "grey alpha {n}");

                let s = &src[..n * 4 + extra];
                let mut got = vec![9u8; n * 3];
                rgba8_to_rgb8(s, &mut got);
                let want: Vec<u8> = s.as_chunks::<4>().0[..n]
                    .iter()
                    .flat_map(|p| [p[0], p[1], p[2]])
                    .collect();
                assert_eq!(got, want, "RGBA {n}");

                let (r, g, b) = (&src[..n], &src[300..300 + n + extra], &src[700..700 + n]);
                let mut got = vec![9u8; n * 3 + extra];
                planes8_to_rgb8(r, g, b, &mut got);
                let want: Vec<u8> = (0..n).flat_map(|i| [r[i], g[i], b[i]]).collect();
                assert_eq!(&got[..n * 3], &want[..], "planes {n}");
                assert!(got[n * 3..].iter().all(|&v| v == 9));
            }
        }
    }

    /// Rows of random samples, every length up to a few vectors and some longer, 1 to 6
    /// samples per pixel: the dispatched loop (SSSE3 or NEON for 1 to 4) and the plain one
    /// decode the same samples, the tail and rows shorter than one vector too.
    #[test]
    fn predictor2_matches_the_plain_loop() {
        let mut rng = Rng::new(0x5eed);
        for spp in 1..=6 {
            for n in (0..=100).chain([127, 128, 129, 255, 256, 257, 1000, 1537]) {
                let src: Vec<u8> = (0..n).map(|_| rng.next_u64() as u8).collect();
                let (mut fast, mut plain) = (src.clone(), src.clone());
                undo_predictor2_u8(&mut fast, spp);
                predictor2_plain(&mut plain, spp, spp);
                assert_eq!(fast, plain, "8-bit, {spp} samples, {n}");
                let src: Vec<u16> = (0..n).map(|_| rng.next_u64() as u16).collect();
                let (mut fast, mut plain) = (src.clone(), src.clone());
                undo_predictor2_u16(&mut fast, spp);
                predictor2_plain(&mut plain, spp, spp);
                assert_eq!(fast, plain, "16-bit, {spp} samples, {n}");
            }
        }
    }

    /// The plain loop is the running sum per sample: a row of ones decodes to 1, 2, 3, ...
    /// per sample, wrapping past 255.
    #[test]
    fn predictor2_is_a_running_sum() {
        for spp in 1..=4 {
            let mut row = vec![1u8; 300 * spp];
            undo_predictor2_u8(&mut row, spp);
            let want: Vec<u8> = (0..300 * spp).map(|i| (i / spp + 1) as u8).collect();
            assert_eq!(row, want, "{spp} samples");
            let mut row = vec![0xffffu16; 100 * spp];
            undo_predictor2_u16(&mut row, spp);
            let want: Vec<u16> = (0..100 * spp)
                .map(|i| 0u16.wrapping_sub((i / spp + 1) as u16))
                .collect();
            assert_eq!(row, want, "{spp} samples");
        }
    }

    /// The plain loop against the dispatched one on the rows of a 512 x 512 tile. Run, not
    /// asserted: `cargo test --release -p lamelle --lib predictor2_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing"]
    fn predictor2_timing() {
        let mut rng = Rng::new(7);
        for spp in [1usize, 3, 4] {
            let row = 512 * spp;
            let src: Vec<u8> = (0..row * 512).map(|_| rng.next_u64() as u8).collect();
            let mut buf = src.clone();
            let plain = best_us(|| {
                buf.copy_from_slice(&src);
                for r in buf.chunks_exact_mut(row) {
                    predictor2_plain(black_box(r), spp, spp);
                }
            });
            let fast = best_us(|| {
                buf.copy_from_slice(&src);
                for r in buf.chunks_exact_mut(row) {
                    undo_predictor2_u8(black_box(r), spp);
                }
            });
            println!("8-bit {spp} samples: plain {plain:.1} us, vector {fast:.1} us");
            let src: Vec<u16> = (0..row * 512).map(|_| rng.next_u64() as u16).collect();
            let mut buf = src.clone();
            let plain = best_us(|| {
                buf.copy_from_slice(&src);
                for r in buf.chunks_exact_mut(row) {
                    predictor2_plain(black_box(r), spp, spp);
                }
            });
            let fast = best_us(|| {
                buf.copy_from_slice(&src);
                for r in buf.chunks_exact_mut(row) {
                    undo_predictor2_u16(black_box(r), spp);
                }
            });
            println!("16-bit {spp} samples: plain {plain:.1} us, vector {fast:.1} us");
        }
    }

    /// The best of 30 runs of 20 calls of `f`, in microseconds per call.
    fn best_us(mut f: impl FnMut()) -> f64 {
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
}
