//! The codecs of an array, from its metadata: what undoes them, and how the samples of a chunk
//! are laid out.

use std::sync::Arc;

use serde_json::Value;
use smallvec::SmallVec;

use crate::core::{
    error::{Error, Feature, Result, bail, unsupported},
    source::{ByteStep, Codec, Container, FrameRule, JpegColor, Packed, RawLayout},
};

use super::{
    json::{list, name_of, shown, usizes},
    names::{CodecNames, ZarrCodec},
};

/// Most codecs of a chunk, of a shard's index or of an array. A few make sense; without a limit,
/// metadata of a few megabytes asks for hundreds of thousands of passes over each chunk.
const MAX_CODECS: usize = 8;

/// The codecs of the chunks of an array, in the order lamelle undoes them.
pub(super) struct Chain {
    /// The byte codecs, the last applied first.
    steps: SmallVec<[ByteStep; 2]>,
    /// The image codec, `None` for plain samples.
    image: Option<ZarrCodec>,
    /// What the configuration of a JPEG codec says of its images.
    jpeg: JpegSpace,
    /// The dimensions of the array in the order they are stored in.
    order: Vec<usize>,
}

/// The samples of JPEG images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct JpegSpace {
    color: JpegColor,
    /// Their colours, 3 or 1, when the configuration says so.
    colors: Option<u32>,
}

/// How a chunk holds the samples of its pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Samples {
    /// Red, green, blue of each pixel together.
    Interleaved,
    /// A plane of each colour, one after another.
    Planar,
    /// One colour.
    One,
}

/// The dimensions of the rows, the columns and the colours of an array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Dims {
    pub y: usize,
    pub x: usize,
    pub c: usize,
}

pub(super) fn unsupported_codec(name: &str) -> Error {
    unsupported(
        Container::Zarr,
        Feature::Compression(format!("codec {}", shown(name)).into()),
    )
}

/// The error of a codec of the chunks whose name has no meaning here: when a caller can give it one,
/// it says how.
fn unknown_codec(name: &str) -> Error {
    if !CodecNames::is_free(name) {
        return unsupported_codec(name);
    }
    let detail = format!(
        "codec {}; if it is another name for a codec lamelle decodes, map it when you build the \
         engine: `zarr_codec` in Rust, `zarr_codecs` in Python, `zarrCodecs` in JavaScript",
        shown(name)
    );
    unsupported(Container::Zarr, Feature::Compression(detail.into()))
}

/// The configuration of a codec, `Null` when it has none.
pub(super) fn configuration(codec: &Value) -> &Value {
    codec.get("configuration").unwrap_or(&Value::Null)
}

/// The list of codecs `v`, [`MAX_CODECS`] at most.
pub(super) fn codecs_of<'v>(v: &'v Value, what: &str) -> Result<&'v [Value]> {
    let all = list(v, what)?;
    if all.len() > MAX_CODECS {
        bail!(
            OutOfRange,
            "Zarr: {what}: a list of {}, more than {MAX_CODECS}",
            all.len()
        );
    }
    Ok(all)
}

/// The codecs of a shard's chunks, or of the chunks of an array of `dims` dimensions without
/// shards.
///
/// # Errors
///
/// One of them is not known or not supported, or they do not make a chain: codecs of the array,
/// one that makes bytes, codecs of bytes.
pub(super) fn chain(codecs: &Value, dims: usize, names: &CodecNames) -> Result<Chain> {
    let mut order: Vec<usize> = (0..dims).collect();
    let mut steps: SmallVec<[ByteStep; 2]> = SmallVec::new();
    let mut image = None;
    let mut jpeg = JpegSpace {
        color: JpegColor::Auto,
        colors: None,
    };
    let mut has_bytes = false;
    for stored in codecs_of(codecs, "codecs")? {
        let name = name_of(stored, "a codec")?;
        match name {
            "transpose" if !has_bytes => {
                order = transposed(&order, configuration(stored))?;
                continue;
            }
            "bytes" if !has_bytes => {
                // samples of one byte have no order of bytes
                has_bytes = true;
                continue;
            }
            "sharding_indexed" => {
                return Err(unsupported(
                    Container::Zarr,
                    Feature::Layout("shards in shards".into()),
                ));
            }
            _ => {}
        }
        let step = match names.find(name) {
            Some(ZarrCodec::Zstd) => ByteStep::Zstd,
            Some(ZarrCodec::Gzip) => ByteStep::Gzip,
            Some(ZarrCodec::Crc32c) => ByteStep::Crc32c,
            Some(codec) if !has_bytes => {
                // of a name of the caller's too: it may state what the images do not
                if codec == ZarrCodec::Jpeg {
                    jpeg = jpeg_space(configuration(stored))?;
                }
                has_bytes = true;
                image = Some(codec);
                continue;
            }
            Some(_) => bail!(
                Inconsistent,
                "Zarr: the image codec {} behind another codec that makes bytes",
                shown(name)
            ),
            None if matches!(name, "transpose" | "bytes") => {
                bail!(Inconsistent, "Zarr: codec {} behind bytes", shown(name))
            }
            None => return Err(unknown_codec(name)),
        };
        if !has_bytes {
            bail!(Inconsistent, "Zarr: codec {} before bytes", shown(name));
        }
        steps.push(step);
    }
    steps.reverse();
    if !has_bytes {
        bail!(Inconsistent, "Zarr: no codec that makes bytes of an array");
    }
    Ok(Chain {
        steps,
        image,
        jpeg,
        order,
    })
}

/// The samples of the JPEG images of a codec: from the settings of the codec `jpeg` of the Zarr
/// extensions, and of `imagecodecs_jpeg`.
///
/// # Errors
///
/// They decode to something else than RGB or one colour, or they are not whole JPEG streams.
fn jpeg_space(configuration: &Value) -> Result<JpegSpace> {
    let is_colour = |v: &Value| match v {
        Value::Null => true,
        Value::String(s) => s.eq_ignore_ascii_case("rgb") || s.eq_ignore_ascii_case("grayscale"),
        _ => false,
    };
    let what = if ["decoded_color_space", "colorspace_data"]
        .iter()
        .any(|key| configuration.get(key).is_some_and(|v| !is_colour(v)))
    {
        "JPEG chunks whose samples are not RGB"
    } else if ["tables", "header"]
        .iter()
        .any(|key| configuration.get(key).is_some_and(|v| !v.is_null()))
    {
        "JPEG chunks without their tables"
    } else {
        // `jpeg`: the markers of the stream decide, when it has any; `imagecodecs_jpeg`: given to the
        // decoder in their place
        let stated = |key| configuration.get(key).filter(|v| !v.is_null());
        let (space, rgb, ycbcr) = match (stated("encoded_color_space"), stated("colorspace_jpeg")) {
            (Some(space), _) => (space, JpegColor::RgbUnlessMarked, JpegColor::Auto),
            (None, Some(space)) => (space, JpegColor::Rgb, JpegColor::YCbCr),
            (None, None) => {
                return Ok(JpegSpace {
                    color: JpegColor::Auto,
                    colors: None,
                });
            }
        };
        let (color, colors) = match space.as_str().map(str::to_ascii_lowercase).as_deref() {
            Some("rgb") => (rgb, 3),
            Some("ycbcr") => (ycbcr, 3),
            Some("grayscale") => (JpegColor::Auto, 1),
            _ => {
                return Err(unsupported(
                    Container::Zarr,
                    Feature::Samples("JPEG chunks that are neither RGB, YCbCr nor grey".into()),
                ));
            }
        };
        return Ok(JpegSpace {
            color,
            colors: Some(colors),
        });
    };
    Err(unsupported(Container::Zarr, Feature::Samples(what.into())))
}

/// `order` with the `transpose` codec of `configuration` applied.
fn transposed(order: &[usize], configuration: &Value) -> Result<Vec<usize>> {
    let by = usizes(
        configuration.get("order"),
        order.len(),
        "the order of transpose",
    )?;
    let mut out = Vec::with_capacity(order.len());
    for &i in &by {
        match order.get(i) {
            Some(d) if !out.contains(d) => out.push(*d),
            _ => bail!(
                Inconsistent,
                "Zarr: the order of transpose is not one of the dimensions"
            ),
        }
    }
    Ok(out)
}

impl Chain {
    /// How a chunk of `colors` colours (1 or 3) of an array of `dims` holds its samples.
    pub fn samples(&self, dims: Dims, colors: u32) -> Result<Samples> {
        if let Some(of_images) = self.jpeg.colors.filter(|&n| n != colors) {
            bail!(
                Inconsistent,
                "Zarr: JPEG images of {of_images} colours in chunks of {colors}"
            );
        }
        if self.image == Some(ZarrCodec::Webp) && colors == 1 {
            // a WebP image has three
            bail!(Inconsistent, "Zarr: WebP images in chunks of one colour");
        }
        let at = |dim: usize| self.order.iter().position(|&d| d == dim);
        let (y, x, c) = (at(dims.y), at(dims.x), at(dims.c));
        let samples = match () {
            () if y >= x => None,
            () if colors == 1 => Some(Samples::One),
            () if c > x => Some(Samples::Interleaved),
            () if c < y && self.image.is_none() => Some(Samples::Planar),
            () => None,
        };
        samples.ok_or_else(|| {
            let what = if self.image.is_some() {
                "image chunks whose dimensions are not rows, columns, colours"
            } else {
                "chunks whose dimensions are neither rows, columns, colours nor colours, rows, columns"
            };
            unsupported(Container::Zarr, Feature::Layout(what.into()))
        })
    }

    /// The bytes of a stored chunk of `pixels` pixels of `colors` colours, when nothing packs it.
    pub fn plain_bytes(&self, pixels: u64, colors: u32) -> Option<u64> {
        (self.image.is_none() && self.steps.is_empty())
            .then(|| pixels.saturating_mul(u64::from(colors)))
    }

    /// The codec of the chunks, for an array of the fill value `fill`.
    pub fn codec(&self, samples: Samples, fill: u8) -> Codec {
        let raw = |components, planar| {
            Codec::Raw(RawLayout::Dicom {
                components,
                allocated: 8,
                stored: 8,
                planar,
            })
        };
        let inner = match self.image {
            None => match samples {
                Samples::Interleaved => raw(3, false),
                Samples::Planar => raw(3, true),
                Samples::One => raw(1, false),
            },
            Some(ZarrCodec::Png) => Codec::Png,
            Some(ZarrCodec::Webp) => Codec::Webp,
            // the byte codecs are never an image
            Some(_) => Codec::Jpeg {
                tables: None,
                color: self.jpeg.color,
                invert: false,
                frame: FrameRule::Exact,
                overwritten_absent: false,
            },
        };
        let packed = |inner| {
            Codec::Packed(Arc::new(Packed {
                steps: self.steps.clone(),
                inner,
                colors: if samples == Samples::One { 1 } else { 3 },
                fill,
            }))
        };
        match samples {
            // a plane that is not stored is of the fill value
            Samples::One => Codec::Planes(Arc::new(packed(inner))),
            // what a PNG or a JPEG image holds is checked against its chunk, and a PNG of a chunk is
            // worth a thread, which `Codec::Png` says of none
            _ if self.steps.is_empty() && !matches!(inner, Codec::Png | Codec::Jpeg { .. }) => {
                inner
            }
            _ => packed(inner),
        }
    }
}
