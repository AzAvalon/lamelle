//! YCbCr to RGB as table lookups: the JPEG constants of OpenSlide's JPEG 2000 path, and the TIFF
//! conversion of libtiff (`YCbCrCoefficients`, `ReferenceBlackWhite`). A codec set builds the
//! shared tables once ([`Tables`]); they hold no state.

use std::ops::Deref;

/// What Cb and Cr add to Y for R, G and B, clamped: the floating-point arithmetic per pixel took
/// half the decoding time of Aperio 33003 tiles. G is `(g_cb[cb] + g_cr[cr]) >> 16`, `g_cb`
/// holding the rounding half.
pub(crate) struct YcbcrTables {
    r: [i32; 256],
    g_cb: [i32; 256],
    g_cr: [i32; 256],
    b: [i32; 256],
}

/// The tables a codec set builds once and every decode shares.
pub(crate) struct Tables {
    /// OpenSlide's JPEG 2000 conversion.
    pub jpeg2000: YcbcrTables,
    /// TIFF's conversion of the default tags, the common case.
    pub tiff: TiffYcbcr,
}

impl Tables {
    pub fn new() -> Tables {
        Tables {
            jpeg2000: YcbcrTables::openslide(),
            tiff: TiffYcbcr::build(TIFF_COEFFICIENTS, TIFF_REFERENCE),
        }
    }
}

impl YcbcrTables {
    /// OpenSlide's JPEG 2000 conversion (`ycbcr_to_rgb` in `j2k/codestream.rs`).
    pub fn openslide() -> YcbcrTables {
        let mut t = YcbcrTables {
            r: [0; 256],
            g_cb: [0; 256],
            g_cr: [0; 256],
            b: [0; 256],
        };
        for v in 0..256 {
            let c = f64::from(v as i32 - 128);
            t.r[v] = (1.402 * c).round() as i32;
            t.g_cb[v] = (65536.0 * (0.5 - 0.34414 * c)).round() as i32;
            t.g_cr[v] = (65536.0 * (-0.71414 * c)).round() as i32;
            t.b[v] = (1.772 * c).round() as i32;
        }
        t
    }

    /// What the conversion adds to Y for R, G and B.
    #[inline]
    pub fn delta(&self, cb: u8, cr: u8) -> [i32; 3] {
        let (cb, cr) = (cb as usize, cr as usize);
        // |g_cb + g_cr| < 2^24: no overflow
        let g = (self.g_cb[cb] + self.g_cr[cr]) >> 16;
        [self.r[cr], g, self.b[cb]]
    }

    #[inline]
    pub fn rgb(&self, y: i32, cb: u8, cr: u8) -> [u8; 3] {
        self.delta(cb, cr).map(|d| (y + d).clamp(0, 255) as u8)
    }
}

/// TIFF `YCbCrCoefficients` default (ITU-R BT.601).
pub(crate) const TIFF_COEFFICIENTS: [f32; 3] = [0.299, 0.587, 0.114];

/// TIFF `ReferenceBlackWhite` for YCbCr when the tag is absent (libtiff's default): full range.
pub(crate) const TIFF_REFERENCE: [f32; 6] = [0.0, 255.0, 128.0, 255.0, 128.0, 255.0];

/// TIFF YCbCr (Photometric 6) to RGB, the arithmetic of libtiff's `TIFFYCbCrToRGBInit` (what
/// OpenSlide reads these images with): 16-bit fixed point, single-precision factors.
pub(crate) struct TiffYcbcr {
    y: [i32; 256],
    c: YcbcrTables,
}

impl TiffYcbcr {
    /// The tables of `coefficients` (luma weights of R, G, B) and `reference` (black and white
    /// codes of Y, Cb, Cr), the default ones (`default`, [`Tables::tiff`]) shared.
    pub fn of(
        default: &TiffYcbcr,
        coefficients: [f32; 3],
        reference: [f32; 6],
    ) -> TiffYcbcrRef<'_> {
        if coefficients == TIFF_COEFFICIENTS && reference == TIFF_REFERENCE {
            TiffYcbcrRef::Shared(default)
        } else {
            TiffYcbcrRef::Owned(Box::new(TiffYcbcr::build(coefficients, reference)))
        }
    }

    fn build([lr, lg, lb]: [f32; 3], rbw: [f32; 6]) -> TiffYcbcr {
        let fix = |x: f32| (f64::from(x) * 65536.0 + 0.5) as i32;
        let half = 1 << 15;
        let f1 = 2.0 - 2.0 * lr;
        let d1 = fix(f1.clamp(0.0, 2.0));
        let d2 = -fix((lr * f1 / lg).clamp(0.0, 2.0));
        let f3 = 2.0 - 2.0 * lb;
        let d3 = fix(f3.clamp(0.0, 2.0));
        let d4 = -fix((lb * f3 / lg).clamp(0.0, 2.0));
        // libtiff's Code2V: the black code truncated, the range not
        let code = |c: i32, black: f32, white: f32, range: f32| {
            let span = if white - black != 0.0 {
                white - black
            } else {
                1.0
            };
            let v = (c - black as i32) as f32 * range / span;
            v.clamp(-128.0 * 32.0, 128.0 * 32.0) as i32
        };
        let mut t = TiffYcbcr {
            y: [0; 256],
            c: YcbcrTables {
                r: [0; 256],
                g_cb: [0; 256],
                g_cr: [0; 256],
                b: [0; 256],
            },
        };
        for i in 0..256 {
            let x = i as i32 - 128;
            let cr = code(x, rbw[4] - 128.0, rbw[5] - 128.0, 127.0);
            let cb = code(x, rbw[2] - 128.0, rbw[3] - 128.0, 127.0);
            t.c.r[i] = (d1 * cr + half) >> 16;
            t.c.b[i] = (d3 * cb + half) >> 16;
            t.c.g_cr[i] = d2 * cr;
            t.c.g_cb[i] = d4 * cb + half;
            t.y[i] = code(x + 128, rbw[0], rbw[1], 255.0);
        }
        t
    }

    #[inline]
    pub fn rgb(&self, y: u8, cb: u8, cr: u8) -> [u8; 3] {
        self.c.rgb(self.y[y as usize], cb, cr)
    }
}

/// The default tables or the tables of one image.
pub(crate) enum TiffYcbcrRef<'a> {
    Shared(&'a TiffYcbcr),
    Owned(Box<TiffYcbcr>),
}

impl Deref for TiffYcbcrRef<'_> {
    type Target = TiffYcbcr;
    fn deref(&self) -> &TiffYcbcr {
        match self {
            TiffYcbcrRef::Shared(t) => t,
            TiffYcbcrRef::Owned(t) => t,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default() -> TiffYcbcr {
        TiffYcbcr::build(TIFF_COEFFICIENTS, TIFF_REFERENCE)
    }

    /// libtiff's tables of the default tags (`TIFFYCbCrToRGBInit`, libtiff 4.5): 1.402, -0.714136,
    /// 1.772, -0.344136 in 16-bit fixed point.
    #[test]
    fn tiff_default_tables_are_libtiffs() {
        let t = TiffYcbcr::build(TIFF_COEFFICIENTS, TIFF_REFERENCE);
        for i in 0..256 {
            let x = i as i32 - 128;
            assert_eq!(t.y[i], i as i32);
            assert_eq!(t.c.r[i], (91881 * x + (1 << 15)) >> 16);
            assert_eq!(t.c.b[i], (116130 * x + (1 << 15)) >> 16);
            assert_eq!(t.c.g_cr[i], -46802 * x);
            assert_eq!(t.c.g_cb[i], -22553 * x + (1 << 15));
        }
        // points of libtiff's TIFFYCbCrtoRGB
        for (ycc, rgb) in [
            ([128, 128, 128], [128, 128, 128]),
            ([255, 255, 255], [255, 121, 255]),
            ([0, 0, 0], [0, 135, 0]),
            ([100, 30, 200], [201, 82, 0]),
            ([77, 250, 3], [0, 124, 255]),
        ] {
            assert_eq!(t.rgb(ycc[0], ycc[1], ycc[2]), rgb, "{ycc:?}");
        }
    }

    /// Studio range (16-235, chroma 16-240) stretches to full range.
    #[test]
    fn reference_black_white_scales() {
        let d = default();
        let t = TiffYcbcr::of(
            &d,
            TIFF_COEFFICIENTS,
            [16.0, 235.0, 128.0, 240.0, 128.0, 240.0],
        );
        assert!(matches!(t, TiffYcbcrRef::Owned(_)));
        // points of libtiff's TIFFYCbCrtoRGB
        assert_eq!(t.rgb(16, 128, 128), [0, 0, 0]);
        assert_eq!(t.rgb(235, 128, 128), [255, 255, 255]);
        assert_eq!(t.rgb(128, 128, 128), [130, 130, 130]);
        assert_eq!(t.rgb(100, 30, 200), [211, 77, 0]);
        assert!(matches!(
            TiffYcbcr::of(&d, TIFF_COEFFICIENTS, TIFF_REFERENCE),
            TiffYcbcrRef::Shared(_)
        ));
    }

    /// OpenSlide's JPEG 2000 tables at their ends: Cb and Cr 0, 128 and 255.
    #[rstest::rstest]
    #[case::neutral(128, 128, [0, 0, 0])]
    #[case::low(0, 0, [-179, 135, -227])]
    #[case::high(255, 255, [178, -134, 225])]
    #[case::cb_only(0, 128, [0, 44, -227])]
    #[case::cr_only(128, 0, [-179, 91, 0])]
    fn j2k_deltas(#[case] cb: u8, #[case] cr: u8, #[case] want: [i32; 3]) {
        assert_eq!(YcbcrTables::openslide().delta(cb, cr), want);
    }

    /// Y out of 0..=255 (JPEG 2000 components are not clamped before the conversion) and
    /// channels landing exactly on 0 or 255: each channel clamped on its own.
    #[rstest::rstest]
    #[case::y_far_below(-1000, 128, 128, [0, 0, 0])]
    #[case::y_far_above(1000, 128, 128, [255, 255, 255])]
    #[case::y_negative_deltas_up(-100, 255, 255, [78, 0, 125])]
    #[case::y_past_255_deltas_down(300, 0, 0, [121, 255, 73])]
    #[case::red_exactly_0(179, 128, 0, [0, 255, 179])]
    #[case::red_one_under_0(178, 128, 0, [0, 255, 178])]
    #[case::blue_exactly_255(30, 255, 128, [30, 0, 255])]
    fn rgb_clamps_each_channel(
        #[case] y: i32,
        #[case] cb: u8,
        #[case] cr: u8,
        #[case] want: [u8; 3],
    ) {
        assert_eq!(YcbcrTables::openslide().rgb(y, cb, cr), want);
    }

    /// A luma weight of 1 for red (none for the others): red is Y, Cr adds nothing to it.
    #[test]
    fn red_luma_weight_1_takes_red_from_y() {
        let d = default();
        let t = TiffYcbcr::of(&d, [1.0, 0.5, 0.0], TIFF_REFERENCE);
        for cr in [0, 77, 128, 255] {
            assert_eq!(t.rgb(90, 128, cr)[0], 90, "cr {cr}");
        }
        // blue: 2 - 2 * 0 = 2 per unit of Cb, clamped
        assert_eq!(t.rgb(100, 129, 128)[2], 102);
        assert_eq!(t.rgb(100, 255, 128)[2], 255);
    }

    /// Black and white codes the same (a span of 0): read as a span of 1, every code past black
    /// saturating, nothing dividing by zero.
    #[rstest::rstest]
    #[case::black(0, [0, 0, 0])]
    #[case::one_past(1, [255, 255, 255])]
    #[case::white(255, [255, 255, 255])]
    fn equal_black_and_white_codes(#[case] y: u8, #[case] want: [u8; 3]) {
        let d = default();
        let t = TiffYcbcr::of(
            &d,
            TIFF_COEFFICIENTS,
            [0.0, 0.0, 128.0, 128.0, 128.0, 128.0],
        );
        assert_eq!(t.rgb(y, 128, 128), want);
    }

    /// Codes far out of range are clamped to 32 times the range, never overflowing.
    #[test]
    fn reference_codes_at_the_checked_bounds() {
        let d = default();
        let t = TiffYcbcr::of(
            &d,
            TIFF_COEFFICIENTS,
            [-65535.0, 65535.0, -65535.0, 65535.0, 65535.0, -65535.0],
        );
        // Y codes 0 and 255 within -65535..65535: both 127 (truncated)
        assert_eq!(t.y[0], 127);
        assert_eq!(t.y[255], 127);
    }
}
