//! What an open of an iSyntax file parses from its header.

use std::collections::HashMap;

use bytes::Bytes;

use crate::{core::cursor::wide, formats::properties::Properties};

use super::{codeblocks::TileCbs, envelopes::Polygon};

/// What an open parses from the header, the same for every open of a version of the file.
pub(super) struct Header {
    pub(super) version: u32,
    pub(super) max_scale: u32,
    /// Tile grid of level 0 (padded, power of two).
    pub(super) grid0: (u64, u64),
    /// (scale, x, y) -> codeblocks; a tile exists iff it is here.
    pub(super) tiles: HashMap<u64, TileCbs>,
    /// API pixel -> tile-grid pixel offset, per level.
    pub(super) offsets: Vec<i64>,
    /// First pixel of each level's valid range, in SDK pixels of the level.
    pub(super) starts: Vec<i64>,
    pub(super) dims: Vec<(u64, u64)>,
    /// Valid data envelopes at level 0 (API pixels).
    pub(super) envelopes: Vec<Polygon>,
    /// The base64 text of each associated JPEG, from the XML header.
    pub(super) associated: Vec<(String, Bytes)>,
    pub(super) properties: Properties,
}

impl Header {
    /// Bytes the slide holds of the header for its life: the map of the codeblocks and the text
    /// of the associated images.
    pub(super) fn kept_bytes(&self) -> u64 {
        let tiles = self.tiles.len() * size_of::<(u64, TileCbs)>();
        let text: usize = self.associated.iter().map(|(_, text)| text.len()).sum();
        wide(tiles + text)
    }
}
