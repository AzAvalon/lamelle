//! LeGall 5/3 wavelet synthesis (integer lifting).

/// One 5/3 synthesis step on rows `[L | H]` of `n` coefficients each (cas = 1: low on odd).
/// `tmp` holds at least `2n` values: odd then even samples, each run contiguous so that the
/// loops vectorize, interleaved at the end.
#[inline]
pub(super) fn idwt_row(x: &mut [i16], tmp: &mut [i32]) {
    let n = x.len() / 2;
    let (l, h) = x.split_at(n);
    let (odd, even) = tmp[..2 * n].split_at_mut(n);
    for i in 0..n - 1 {
        odd[i] = i32::from(l[i]) - ((i32::from(h[i]) + i32::from(h[i + 1]) + 2) >> 2);
    }
    odd[n - 1] = i32::from(l[n - 1]) - ((i32::from(h[n - 1]) + 1) >> 1);
    even[0] = i32::from(h[0]) + odd[0];
    for i in 1..n {
        even[i] = i32::from(h[i]) + ((odd[i - 1] + odd[i]) >> 1);
    }
    for (o, (&e, &d)) in x
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(even.iter().zip(odd.iter()))
    {
        *o = [e as i16, d as i16];
    }
}

/// Rows then columns on a buffer of rows of `w` values (`[L | H]`; the rows of L first, then
/// those of H). `tmp` holds at least `w` values.
pub(super) fn idwt_2d(buf: &mut [i16], out: &mut [i16], w: usize, tmp: &mut [i32]) {
    for row in buf.chunks_exact_mut(w) {
        idwt_row(row, &mut tmp[..w]);
    }
    // columns, done row-wise so the inner loops run over contiguous rows (zipped slices: no
    // bounds checks, no branch inside, they vectorize)
    let n = buf.len() / w / 2;
    let (low, high) = buf.split_at(n * w);
    fn row(b: &[i16], i: usize, w: usize) -> &[i16] {
        &b[i * w..(i + 1) * w]
    }
    // odd rows: L less the mean of the H rows around (the last one has only one)
    for i in 0..n {
        let (l, h) = (row(low, i, w), row(high, i, w));
        let o = &mut out[(2 * i + 1) * w..(2 * i + 2) * w];
        if i + 1 < n {
            let hn = row(high, i + 1, w);
            for (((o, &l), &h), &hn) in o.iter_mut().zip(l).zip(h).zip(hn) {
                *o = (i32::from(l) - ((i32::from(h) + i32::from(hn) + 2) >> 2)) as i16;
            }
        } else {
            for ((o, &l), &h) in o.iter_mut().zip(l).zip(h) {
                *o = (i32::from(l) - ((i32::from(h) + 1) >> 1)) as i16;
            }
        }
    }
    // even rows: H plus the mean of the odd rows around (the first row's twice its next)
    for i in 0..n {
        let h = row(high, i, w);
        let (before, rest) = out.split_at_mut(2 * i * w);
        let (o, after) = rest.split_at_mut(w);
        let next = &after[..w];
        let prev = if i == 0 {
            next
        } else {
            &before[(2 * i - 1) * w..]
        };
        for (((o, &h), &p), &q) in o.iter_mut().zip(h).zip(prev).zip(next) {
            *o = (i32::from(h) + ((i32::from(p) + i32::from(q)) >> 1)) as i16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_constant_low_band_reconstructs_a_constant() {
        let mut row = [7i16, 7, 7, 7, 0, 0, 0, 0];
        let mut tmp = [0i32; 8];
        idwt_row(&mut row, &mut tmp);
        assert_eq!(row, [7; 8]);
        // 2-D: low-low quadrant constant, high bands zero
        let w = 16;
        let mut buf = vec![0i16; w * w];
        for r in 0..w / 2 {
            buf[r * w..r * w + w / 2].fill(-12);
        }
        let mut out = vec![0i16; w * w];
        idwt_2d(&mut buf, &mut out, w, &mut [0; 16]);
        assert!(out.iter().all(|&v| v == -12));
    }

    #[test]
    fn a_high_band_impulse_stays_local() {
        let mut row = [0i16; 16];
        row[8 + 3] = 64; // H[3]
        let mut tmp = [0i32; 16];
        idwt_row(&mut row, &mut tmp);
        // the 5/3 synthesis of H[3] (low samples on odd positions): -1/8, -1/4, 3/4, -1/4, -1/8
        assert_eq!(row, [0, 0, 0, 0, -8, -16, 48, -16, -8, 0, 0, 0, 0, 0, 0, 0]);
    }
}
