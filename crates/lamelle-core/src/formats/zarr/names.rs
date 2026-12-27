//! The codecs of Zarr by name, and the names a caller adds.

use std::{collections::HashMap, fmt, str::FromStr};

use crate::core::error::{InvalidRequest, Result};

/// The names of the specification of Zarr that are not in [`ZarrCodec`]. They mean the same in
/// every file, so a caller gives them no other meaning.
const STANDARD: [&str; 4] = ["blosc", "bytes", "sharding_indexed", "transpose"];

/// A codec of Zarr chunks that lamelle decodes, for a name of your own
/// (`EngineBuilder::zarr_codec`): some writers store ordinary images under a codec name that is not
/// a registered one.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ZarrCodec {
    /// JPEG images, each a chunk.
    Jpeg,
    /// PNG images, each a chunk.
    Png,
    /// WebP images, lossless or lossy, each a chunk.
    Webp,
    /// Zstandard frames.
    Zstd,
    /// Gzip members.
    Gzip,
    /// A CRC-32C behind the bytes.
    Crc32c,
}

impl ZarrCodec {
    const ALL: [ZarrCodec; 6] = [
        ZarrCodec::Jpeg,
        ZarrCodec::Png,
        ZarrCodec::Webp,
        ZarrCodec::Zstd,
        ZarrCodec::Gzip,
        ZarrCodec::Crc32c,
    ];

    /// Its name in lower case, as the bindings take it: `"jpeg"`, `"webp"`...
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZarrCodec::Jpeg => "jpeg",
            ZarrCodec::Png => "png",
            ZarrCodec::Webp => "webp",
            ZarrCodec::Zstd => "zstd",
            ZarrCodec::Gzip => "gzip",
            ZarrCodec::Crc32c => "crc32c",
        }
    }

    /// The codec that files call `name`: its own name, or the one the Python package imagecodecs
    /// gives its images.
    pub(super) fn of_file(name: &str) -> Option<ZarrCodec> {
        match name.strip_prefix("imagecodecs_") {
            Some(image @ ("jpeg" | "png" | "webp")) => image.parse().ok(),
            Some(_) => None,
            None => name.parse().ok(),
        }
    }
}

impl fmt::Display for ZarrCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The text is not the name of a [`ZarrCodec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnknownZarrCodec;

impl fmt::Display for UnknownZarrCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a Zarr codec lamelle decodes: ")?;
        for (i, codec) in ZarrCodec::ALL.iter().enumerate() {
            let before = if i == 0 { "" } else { ", " };
            write!(f, "{before}{codec}")?;
        }
        Ok(())
    }
}

impl std::error::Error for UnknownZarrCodec {}

impl FromStr for ZarrCodec {
    type Err = UnknownZarrCodec;

    fn from_str(name: &str) -> std::result::Result<ZarrCodec, UnknownZarrCodec> {
        ZarrCodec::ALL
            .into_iter()
            .find(|codec| codec.name() == name)
            .ok_or(UnknownZarrCodec)
    }
}

/// The names a caller added, each with the codec it stands for.
#[derive(Clone, Debug, Default)]
pub(crate) struct CodecNames(HashMap<String, ZarrCodec>);

impl CodecNames {
    pub fn add(&mut self, name: String, codec: ZarrCodec) {
        self.0.insert(name, codec);
    }

    /// Whether a caller can say what `name` stands for: it is not empty and has no meaning yet.
    pub fn is_free(name: &str) -> bool {
        !name.is_empty() && !STANDARD.contains(&name) && ZarrCodec::of_file(name).is_none()
    }

    /// Fails when one of the names is empty or already has a meaning.
    pub fn check(&self) -> Result<()> {
        if self.0.contains_key("") {
            return Err(InvalidRequest::Settings("a Zarr codec of an empty name".into()).into());
        }
        match self.0.keys().filter(|name| !CodecNames::is_free(name)).min() {
            None => Ok(()),
            Some(name) => Err(InvalidRequest::Settings(
                format!("the Zarr codec {name:?} already has a meaning: only other names can be given one")
                    .into(),
            )
            .into()),
        }
    }

    /// The codec a file calls `name`.
    pub fn find(&self, name: &str) -> Option<ZarrCodec> {
        ZarrCodec::of_file(name).or_else(|| self.0.get(name).copied())
    }
}
