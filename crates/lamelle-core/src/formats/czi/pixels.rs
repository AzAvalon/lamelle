//! What a subblock's pixel data is: the checks of its pixel type and compression, and the
//! codec that decodes it (uncompressed, Zstandard v0, or v1 with its header and the optional
//! HiLo byte packing, or JPEG XR; BGR24, or BGR48 reduced to its high bytes as OpenSlide does).

use crate::{
    codecs::check_size,
    core::{
        error::{CodecName, Feature, Result, bail, unsupported},
        limits::Limits,
        source::{Codec, Container, RawLayout},
    },
};

use super::container::{
    COMPRESSION_JPEG_XR, COMPRESSION_NONE, COMPRESSION_ZSTD0, COMPRESSION_ZSTD1, PIXEL_BGR24,
    PIXEL_BGR48, Subblock,
};

/// Whether lamelle reads the subblock's pixel type and compression; `Unsupported` otherwise.
pub(super) fn check(sb: &Subblock, limits: &Limits) -> Result<()> {
    if !matches!(sb.pixel_type, PIXEL_BGR24 | PIXEL_BGR48) {
        return Err(unsupported(
            Container::Czi,
            Feature::Samples(format!("pixel type {}", pixel_type_name(sb.pixel_type)).into()),
        ));
    }
    let (w, h) = (u64::from(sb.w), u64::from(sb.h));
    match sb.compression {
        COMPRESSION_ZSTD0 | COMPRESSION_ZSTD1 => check_size(CodecName::Zstd, w, h, limits),
        COMPRESSION_JPEG_XR => check_size(CodecName::JpegXr, w, h, limits),
        // no codec: the subblock's declared size alone is too large
        COMPRESSION_NONE => {
            let max = limits.decode_pixels;
            match w.checked_mul(h) {
                Some(n) if n <= max => Ok(()),
                _ => bail!(
                    OutOfRange,
                    "CZI: subblock of {w}x{h} pixels, more than {max}"
                ),
            }
        }
        c => Err(unsupported(
            Container::Czi,
            Feature::Compression(format!("compression {}", compression_name(c)).into()),
        )),
    }
}

/// The codec of a subblock's data, once [`check`] has passed: `None` otherwise.
pub(super) fn codec(sb: &Subblock) -> Option<Codec> {
    let wide = sb.pixel_type == PIXEL_BGR48;
    let layout = RawLayout::Bgr { wide };
    Some(match sb.compression {
        COMPRESSION_NONE => Codec::Raw(layout),
        COMPRESSION_ZSTD0 => Codec::Zstd {
            czi_header: false,
            layout,
        },
        COMPRESSION_ZSTD1 => Codec::Zstd {
            czi_header: true,
            layout,
        },
        COMPRESSION_JPEG_XR => Codec::JpegXr { wide },
        _ => return None,
    })
}

fn pixel_type_name(t: i32) -> String {
    const NAMES: [&str; 14] = [
        "GRAY8",
        "GRAY16",
        "GRAY32FLOAT",
        "BGR24",
        "BGR48",
        "5",
        "6",
        "7",
        "BGR96FLOAT",
        "BGRA32",
        "GRAY64COMPLEX",
        "BGR192COMPLEX",
        "GRAY32",
        "GRAY64",
    ];
    usize::try_from(t)
        .ok()
        .and_then(|i| NAMES.get(i))
        .map_or_else(|| t.to_string(), |n| n.to_string())
}

fn compression_name(c: i32) -> String {
    match c {
        1 => "JPEG".into(),
        2 => "LZW".into(),
        COMPRESSION_JPEG_XR => "JPEG XR".into(),
        c => c.to_string(),
    }
}

/// The most data bytes a subblock may have: its samples uncompressed, twice over for a
/// compressed stream (JPEG XR may grow on noise), and some.
pub(super) fn max_data_len(sb: &Subblock) -> u64 {
    2 * u64::from(sb.w) * u64::from(sb.h) * sb.bytes_per_pixel() as u64 + (64 << 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::Error;

    fn sb(pixel_type: i32, compression: i32, w: u32, h: u32) -> Subblock {
        Subblock {
            pos: 0,
            pixel_type,
            compression,
            x: 0,
            y: 0,
            w,
            h,
            downsample: 1,
            scene: 0,
            m: 0,
            dimensions: 2,
        }
    }

    #[test]
    fn unsupported_layouts() {
        let limits = Limits::DEFAULT;
        for s in [
            sb(0, COMPRESSION_NONE, 1, 1),
            sb(9, COMPRESSION_NONE, 1, 1),
            sb(-1, COMPRESSION_NONE, 1, 1),
            sb(PIXEL_BGR24, 1, 1, 1),
            sb(PIXEL_BGR24, 2, 1, 1),
            sb(PIXEL_BGR24, 99, 1, 1),
        ] {
            assert!(
                matches!(check(&s, &limits), Err(Error::Unsupported { .. })),
                "{s:?}"
            );
            assert!(
                codec(&s).is_none() || s.compression == COMPRESSION_NONE,
                "{s:?}"
            );
        }
        let e = check(
            &sb(PIXEL_BGR24, COMPRESSION_NONE, 1 << 20, 1 << 20),
            &limits,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(
            e.ends_with("1048576x1048576 pixels, more than 134217728"),
            "{e}"
        );
        assert!(!e.contains("Zstandard"), "{e}");
    }

    /// Each compression to its codec; the pixel type sets the sample width.
    #[test]
    fn codecs() {
        let wide = RawLayout::Bgr { wide: true };
        assert!(matches!(
            codec(&sb(PIXEL_BGR48, COMPRESSION_NONE, 1, 1)),
            Some(Codec::Raw(l)) if l == wide
        ));
        assert!(matches!(
            codec(&sb(PIXEL_BGR24, COMPRESSION_ZSTD0, 1, 1)),
            Some(Codec::Zstd {
                czi_header: false,
                ..
            })
        ));
        assert!(matches!(
            codec(&sb(PIXEL_BGR24, COMPRESSION_ZSTD1, 1, 1)),
            Some(Codec::Zstd {
                czi_header: true,
                ..
            })
        ));
        assert!(matches!(
            codec(&sb(PIXEL_BGR48, COMPRESSION_JPEG_XR, 1, 1)),
            Some(Codec::JpegXr { wide: true })
        ));
    }

    /// The most data bytes of a subblock: twice its samples and 64 KiB.
    #[test]
    fn data_lengths() {
        assert_eq!(max_data_len(&sb(PIXEL_BGR24, 0, 2, 3)), 2 * 18 + (64 << 10));
        assert_eq!(max_data_len(&sb(PIXEL_BGR48, 0, 2, 3)), 2 * 36 + (64 << 10));
    }
}
