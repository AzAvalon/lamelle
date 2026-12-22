//! A tiled (or stripped) TIFF image: its checks at open, the level the executor reads, and
//! the index of its tiles, loaded through the read's tables on first use.

use std::sync::Arc;

use bytes::Bytes;
use smallvec::SmallVec;

use super::{Endian, Entry, Ifd, IntArray, Tiff, fits, tag};
use crate::core::{
    cursor::saturating_usize,
    error::{CorruptKind, Error, Feature, Limit, Result, corrupt, unsupported},
    geom::{Extent, Grid, Point, Region, Size},
    io::Access,
    limits::Limits,
    plan::{Need, PlanError, TableId, Tables},
    source::{
        BlobId, ChunkIndex, Codec, Container, DataRegions, FrameRule, J2kColor, JpegColor, Layout,
        LevelSource, Loc, Missing, SampleSpec, Samples, Ycbcr,
    },
};
use crate::{codecs::SAMPLE_COMPRESSIONS, core::io::Blob, formats::regions::grid_regions};

/// No level is wider or taller.
pub(crate) const MAX_LEVEL_SIDE: u64 = 1 << 31;

/// Most tiles (of every plane) one image may declare.
const MAX_TILES: u64 = 1 << 26;

/// Largest `JPEGTables` of an image: four quantization and eight Huffman tables, all a stream may
/// define, take under 3 KiB, and the samples' about 600 bytes.
const MAX_JPEG_TABLES: usize = 64 << 10;

/// A damaged TIFF image, described by `detail`.
#[cold]
fn damaged(detail: String) -> Error {
    corrupt(CorruptKind::Other, detail)
}

/// Something a TIFF image uses that is not read.
#[cold]
fn not_read(feature: Feature) -> Error {
    unsupported(Container::Tiff, feature)
}

/// One TIFF image, as its directory describes it, checked.
#[derive(Clone, Debug)]
pub(crate) struct TiffImage {
    pub ifd: usize,
    /// The size its directory gives.
    pub width: u64,
    pub height: u64,
    /// The size of the level it is read as: the directory's, or the smaller one a driver knows
    /// (Philips pads its levels to whole tiles). The rows of the tile tables stay those of the
    /// directory's size.
    pub level: Extent,
    /// Tile size, or for strips the image width by the rows of a strip as read.
    pub tile: Size,
    /// Tiles (true) or strips (false).
    pub tiled: bool,
    /// Rows of a stored strip: `tile.h`, unless [`TiffImage::split_strips`] cut the strips into
    /// shorter ones.
    strip_rows: u32,
    pub compression: u16,
    pub photometric: u16,
    /// What the components of its JPEG streams are, by its photometric; as the streams say when
    /// it gives none.
    jpeg_color: JpegColor,
    pub samples: Samples,
    /// Shared by the copies of the image (its codec, its index, its regions).
    pub jpeg_tables: Option<Bytes>,
    /// 1, or 3 when red, green and blue are stored as separate planes (planar configuration 2).
    pub planes: u16,
    /// The entries of the tile offsets and byte counts, and the byte order to read them: the
    /// arrays are loaded on first use, and checked against the grid then.
    offsets: Option<Entry>,
    counts: Option<Entry>,
    endian: Endian,
}

/// `YCbCrSubsampling`, `YCbCrCoefficients` and `ReferenceBlackWhite`, the defaults for absent
/// tags; checked by [`Samples::check`].
async fn ycbcr_tags(tiff: &Tiff, blob: &dyn Blob, ifd: &Ifd) -> Result<Ycbcr> {
    let mut y = Ycbcr::DEFAULT;
    if let Some(v) = tiff.u64s(blob, ifd, tag::YCBCR_SUBSAMPLING).await? {
        // the spec's two values; 0 for a short tag, refused
        y.subsampling = [0, 1].map(|i| {
            v.get(i)
                .map_or(0, |&s| u16::try_from(s).unwrap_or(u16::MAX))
        });
    }
    if let Some(v) = tiff.f64s(blob, ifd, tag::YCBCR_COEFFICIENTS, 3).await? {
        #[allow(clippy::cast_possible_truncation, reason = "f32 coefficients")]
        let c = [0, 1, 2].map(|i| v.get(i).map_or(f32::NAN, |&c| c as f32));
        y.coefficients = c;
    }
    if let Some(v) = tiff.f64s(blob, ifd, tag::REFERENCE_BLACK_WHITE, 6).await? {
        #[allow(clippy::cast_possible_truncation, reason = "f32 references")]
        let r = [0, 1, 2, 3, 4, 5].map(|i| v.get(i).map_or(f32::NAN, |&c| c as f32));
        y.reference = r;
    }
    Ok(y)
}

impl TiffImage {
    /// The image of directory `index`; separate planes are refused.
    pub async fn new(tiff: &Tiff, blob: &dyn Blob, index: usize) -> Result<TiffImage> {
        Self::open(tiff, blob, index, false).await
    }

    /// As [`TiffImage::new`], and 8-bit RGB stored as separate planes is read too.
    pub async fn with_planes(tiff: &Tiff, blob: &dyn Blob, index: usize) -> Result<TiffImage> {
        Self::open(tiff, blob, index, true).await
    }

    async fn open(
        tiff: &Tiff,
        blob: &dyn Blob,
        index: usize,
        planar_ok: bool,
    ) -> Result<TiffImage> {
        // indices come from the files too (Leica XML)
        let ifd = tiff
            .ifds
            .get(index)
            .ok_or_else(|| damaged(format!("TIFF directory {index} of {}", tiff.ifds.len())))?;
        let width = tiff.u64(ifd, tag::IMAGE_WIDTH).unwrap_or(0);
        let height = tiff.u64(ifd, tag::IMAGE_LENGTH).unwrap_or(0);
        if width == 0 || height == 0 {
            return Err(damaged(format!("TIFF directory {index}: empty image")));
        }
        if width > MAX_LEVEL_SIDE || height > MAX_LEVEL_SIDE {
            return Err(damaged(format!(
                "TIFF directory {index}: {width}x{height} pixels"
            )));
        }
        let tiled = tiff.has(ifd, tag::TILE_WIDTH);
        let (tile_w, tile_h): (u32, u32) = if tiled {
            (
                tiff.int(ifd, tag::TILE_WIDTH, 0)?,
                tiff.int(ifd, tag::TILE_LENGTH, 0)?,
            )
        } else {
            let rows = tiff
                .u64(ifd, tag::ROWS_PER_STRIP)
                .unwrap_or(height)
                .min(height);
            (
                fits(tag::IMAGE_WIDTH, width)?,
                fits(tag::ROWS_PER_STRIP, rows)?,
            )
        };
        if tile_w == 0 || tile_h == 0 {
            return Err(damaged(format!("TIFF directory {index}: zero tile size")));
        }
        let compression = tiff.int(ifd, tag::COMPRESSION, 1)?;
        let mut photometric = tiff.int(ifd, tag::PHOTOMETRIC, 2)?;
        let mut jpeg_color = match photometric {
            2 if tiff.has(ifd, tag::PHOTOMETRIC) => JpegColor::Rgb,
            6 => JpegColor::YCbCr,
            _ => JpegColor::Auto,
        };
        // JPEG: the stream says how chroma is stored
        let ycbcr = if photometric == 6 && SAMPLE_COMPRESSIONS.contains(&compression) {
            ycbcr_tags(tiff, blob, ifd).await?
        } else {
            Ycbcr::DEFAULT
        };
        let bits = tiff.u64_any(blob, ifd, tag::BITS_PER_SAMPLE).await?;
        let mut samples = Samples {
            per_pixel: tiff.int(ifd, tag::SAMPLES_PER_PIXEL, 1)?,
            bits: fits(tag::BITS_PER_SAMPLE, bits.unwrap_or(8))?,
            predictor: tiff.int(ifd, tag::PREDICTOR, 1)?,
            photometric,
            ycbcr,
            big_endian: !tiff.endian.little,
        };
        // samples of different sizes in one pixel (the first size is the one decoded): libtiff
        // refuses them too
        if let Some(e) = tiff
            .entry(ifd, tag::BITS_PER_SAMPLE)
            .filter(|e| bits.is_some() && e.count > 1)
        {
            let (mut raw, mut all) = (Vec::new(), Vec::new());
            let n = e.count.min(samples.per_pixel.into());
            tiff.u64s_range(blob, &e, 0, n, &mut raw, &mut all).await?;
            if all.iter().any(|&b| b != u64::from(samples.bits)) {
                return Err(not_read(Feature::Samples(
                    format!("directory {index}: BitsPerSample differing between samples").into(),
                )));
            }
        }
        let mut planes = 1;
        if tiff.u64(ifd, tag::PLANAR_CONFIG).unwrap_or(1) != 1 && samples.per_pixel > 1 {
            if !planar_ok {
                return Err(not_read(Feature::Samples(
                    format!("directory {index}: separate planes").into(),
                )));
            }
            // three 8-bit grey planes, read as grey and interleaved
            if samples.per_pixel != 3
                || samples.bits != 8
                || photometric != 2
                || matches!(compression, 33003 | 33005 | 34712)
            {
                return Err(not_read(Feature::Samples(
                    format!(
                        "separate planes: {} samples of {} bits, photometric {photometric}, \
                         compression {compression}",
                        samples.per_pixel, samples.bits
                    )
                    .into(),
                )));
            }
            planes = 3;
            photometric = 1;
            jpeg_color = JpegColor::Auto;
            samples.per_pixel = 1;
            samples.photometric = 1;
        }
        // JPEG: grey (0 inverted, 1), RGB, YCbCr; CMYK, palette, CIELab would read as RGB
        if compression == 7 && !matches!(photometric, 0 | 1 | 2 | 6) {
            return Err(not_read(Feature::Compression(
                format!("JPEG with photometric {photometric}").into(),
            )));
        }
        if !matches!(compression, 7 | 33003 | 33005 | 34712) {
            // checked here, not on the first tile: a slide no tile of which decodes is refused
            // at open
            if !SAMPLE_COMPRESSIONS.contains(&compression) {
                return Err(not_read(Feature::Compression(
                    format!("compression {compression}").into(),
                )));
            }
            samples.check()?;
        }
        if tiff
            .u64_any(blob, ifd, tag::SAMPLE_FORMAT)
            .await?
            .unwrap_or(1)
            != 1
        {
            return Err(not_read(Feature::Samples("non-integer samples".into())));
        }
        let jpeg_tables = if compression == 7 {
            tiff.bytes(blob, ifd, tag::JPEG_TABLES).await?
        } else {
            None
        };
        if let Some(t) = jpeg_tables.as_ref().filter(|t| t.len() > MAX_JPEG_TABLES) {
            return Err(damaged(format!(
                "TIFF directory {index}: JPEG tables of {} bytes",
                t.len()
            )));
        }
        let mut image = TiffImage {
            ifd: index,
            width,
            height,
            level: Extent {
                w: width,
                h: height,
            },
            tile: Size {
                w: tile_w,
                h: tile_h,
            },
            tiled,
            strip_rows: tile_h,
            compression,
            photometric,
            jpeg_color,
            samples,
            jpeg_tables: jpeg_tables.map(Bytes::from),
            planes,
            offsets: None,
            counts: None,
            endian: tiff.endian,
        };
        // tiled files written before TIFF 6.0 keep the tile table in the strip tags, which
        // libtiff reads as the same field
        let (ot, ct) = if tiled {
            (tag::TILE_OFFSETS, tag::TILE_BYTE_COUNTS)
        } else {
            (tag::STRIP_OFFSETS, tag::STRIP_BYTE_COUNTS)
        };
        image.offsets = tiff
            .entry(ifd, ot)
            .or_else(|| tiff.entry(ifd, tag::STRIP_OFFSETS));
        image.counts = tiff
            .entry(ifd, ct)
            .or_else(|| tiff.entry(ifd, tag::STRIP_BYTE_COUNTS));
        Ok(image)
    }

    /// Tiles or strips the file stores, every plane's: at most [`MAX_TILES`].
    fn stored_count(&self, index: usize) -> Result<u64> {
        let n = if self.tiled {
            self.stored_grid().chunks()
        } else {
            Some(self.height.div_ceil(u64::from(self.strip_rows)))
        };
        n.and_then(|n| n.checked_mul(u64::from(self.planes)))
            .filter(|&n| n <= MAX_TILES)
            .ok_or_else(|| damaged(format!("TIFF directory {index}: too many tiles")))
    }

    /// Cuts uncompressed strips of more than `max_pixels` into strips of fewer rows, each read
    /// on its own: an image stored as one strip is then not read whole for every region.
    /// Compressed strips cannot be cut and stay as stored.
    pub fn split_strips(&mut self, max_pixels: u64) -> Result<()> {
        let (width, rows) = (self.width, u64::from(self.strip_rows));
        // YCbCr data units span several rows, and planes would need a row mapping each: not cut
        if self.tiled
            || self.compression != 1
            || self.samples.photometric == 6
            || self.planes > 1
            || width.saturating_mul(rows) <= max_pixels
        {
            return Ok(());
        }
        let mut part = (max_pixels / width).max(1);
        if self.height > rows {
            // several stored strips: a part must not cross the end of one
            while rows % part != 0 {
                part -= 1;
            }
        }
        if self.height.div_ceil(part) > MAX_TILES {
            return Err(damaged(format!(
                "TIFF directory {}: too many strips",
                self.ifd
            )));
        }
        // at most the stored strip's rows, a u32
        self.tile.h = u32::try_from(part).unwrap_or(u32::MAX);
        Ok(())
    }

    /// The grid of the level: tiles stored at full size, strips clipped at the bottom.
    pub fn grid(&self) -> Grid {
        Grid {
            extent: self.level,
            tile: self.tile,
            origin: Point::default(),
            clipped_edge: !self.tiled,
        }
    }

    /// The grid the tile tables follow, of the directory's size.
    fn stored_grid(&self) -> Grid {
        Grid {
            extent: Extent {
                w: self.width,
                h: self.height,
            },
            ..self.grid()
        }
    }

    /// Where the tables hold tile `index` of the level's grid, in the first plane: a level
    /// narrower than its directory leaves out the last tiles of each row.
    fn stored_index(&self, index: u64) -> u64 {
        let (cols, stored) = (self.grid().cols().max(1), self.stored_grid().cols());
        (index / cols)
            .saturating_mul(stored)
            .saturating_add(index % cols)
    }

    /// How a tile of the image decodes: separate planes as three grey tiles of the plane's
    /// codec, interleaved.
    pub fn codec(&self) -> Codec {
        let plane = self.plane_codec();
        if self.planes > 1 {
            return Codec::Planes(Arc::new(plane));
        }
        plane
    }

    /// How one plane of a tile decodes (the whole tile, when the image has one plane).
    fn plane_codec(&self) -> Codec {
        // no stream of the image holds a frame larger than the tile or strip it declares
        let frame = FrameRule::Within(self.tile);
        match self.compression {
            7 => Codec::Jpeg {
                tables: self.jpeg_tables.clone(),
                color: self.jpeg_color,
                // white is zero
                invert: self.photometric == 0,
                frame,
                overwritten_absent: false,
            },
            // Aperio JPEG 2000: 33003 YCbCr samples, 33005 RGB (or MCT in the codestream)
            33003 => Codec::J2k {
                color: J2kColor::YCbCr,
                frame,
            },
            33005 | 34712 => Codec::J2k {
                color: J2kColor::Rgb,
                frame,
            },
            c => Codec::Samples(Arc::new(SampleSpec {
                compression: c,
                samples: self.samples,
            })),
        }
    }

    /// The level the executor reads: this image's grid and codec, its tiles found through
    /// `blob`'s tables. `image` and `level` name the table in the read's [`Tables`].
    pub fn level(&self, blob: BlobId, image: u16, level: u16, downsample: f64) -> LevelSource {
        let grid = self.grid();
        LevelSource {
            extent: grid.extent,
            downsample,
            tile_hint: self.tile,
            layout: Layout::Grid {
                grid,
                index: Arc::new(self.index(blob, image, level)),
            },
            codecs: SmallVec::from_buf([self.codec()]),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        }
    }

    /// The groups of tiles the file holds ([`grid_regions`]), found from the same table as
    /// the level's reads. A tile of more than `tile_bytes` counts as absent.
    pub fn regions(
        &self,
        blob: BlobId,
        image: u16,
        level: u16,
        tile_bytes: u64,
    ) -> Arc<dyn DataRegions> {
        Arc::new(TiffRegions {
            index: self.index(blob, image, level),
            tile_bytes,
        })
    }

    #[allow(
        dead_code,
        reason = "Aperio draws its empty tiles from the finer level"
    )]
    /// The tiles of the first plane stored with zero bytes, from the same table as the
    /// level's reads (one table per slide).
    ///
    /// # Errors
    ///
    /// The table's bytes are not at hand ([`PlanError::Need`]), or it is damaged.
    pub fn empty_tiles(
        &self,
        blob: BlobId,
        image: u16,
        level: u16,
        t: &Tables<'_>,
    ) -> std::result::Result<Vec<u64>, PlanError> {
        let index = self.index(blob, image, level);
        let table = t.parsed::<TileTable>(index.table, |t| index.load(t))?;
        // the table loaded: the grid's tiles counted and bounded
        let n = self.grid().chunks().unwrap_or(0);
        Ok((0..n)
            .filter(|&i| self.location(&table, self.stored_index(i)).1 == 0)
            .collect())
    }

    /// The groups of tiles the file holds ([`grid_regions`]), read now from the file: for an
    /// open that needs them before any read (ARGOS's bounds). `None` when every tile is held. A
    /// tile of more than [`Limits::tile_bytes`] counts as absent, as in [`TiffImage::regions`].
    ///
    /// # Errors
    ///
    /// The table is damaged, past [`Limits::tile_table_bytes`], or cannot be read.
    pub async fn regions_now(
        &self,
        tiff: &Tiff,
        blob: &dyn Blob,
        limits: &Limits,
    ) -> Result<Option<Vec<Region>>> {
        let n = self.stored_count(self.ifd)?;
        // an offset and a length a tile, against the limit before they are read
        limits.within(Limit::TileTableBytes, n.saturating_mul(16))?;
        let mut arrays = [Vec::new(), Vec::new()];
        for (e, out) in [self.offsets, self.counts].into_iter().zip(&mut arrays) {
            let e = e.filter(|e| e.count >= n).ok_or_else(|| {
                damaged(format!(
                    "TIFF directory {}: fewer tile offsets than its {n} tiles",
                    self.ifd
                ))
            })?;
            let mut raw = Vec::new();
            tiff.u64s_range(blob, &e, 0, n, &mut raw, out).await?;
        }
        let [offsets, counts] = arrays;
        Ok(self.held(&TileTable { offsets, counts }, limits.tile_bytes.as_bytes()))
    }

    /// The groups of tiles `table` says the file holds, `None` when it holds every one.
    fn held(&self, table: &TileTable, tile_bytes: u64) -> Option<Vec<Region>> {
        let grid = self.grid();
        // the table loaded: the grid's tiles counted and bounded
        let tiles = grid.chunks().unwrap_or(0);
        let per_plane = self.stored_grid().chunks().unwrap_or(0);
        let held = |i: u64| {
            let (off, len) = self.location(table, i);
            off != 0 && len != 0 && len <= tile_bytes
        };
        let present: Vec<bool> = (0..tiles)
            .map(|i| {
                let i = self.stored_index(i);
                (0..u64::from(self.planes))
                    .all(|p| held(i.saturating_add(p.saturating_mul(per_plane))))
            })
            .collect();
        (!present.iter().all(|&p| p)).then(|| grid_regions(&present, &grid))
    }

    /// Loads the tile table of this image as level `level` of image `image`, when it is not
    /// loaded yet: a [`PlanError::Need`] until its bytes are at hand.
    pub fn load_table(
        &self,
        blob: BlobId,
        image: u16,
        level: u16,
        t: &Tables<'_>,
    ) -> std::result::Result<(), PlanError> {
        let index = self.index(blob, image, level);
        t.parsed::<TileTable>(index.table, |t| index.load(t))
            .map(|_| ())
    }

    /// The index of the tiles of this image as level `level` of image `image`.
    fn index(&self, blob: BlobId, image: u16, level: u16) -> TiffIndex {
        TiffIndex {
            blob,
            table: TableId {
                image,
                level,
                tag: u32::from(tag::TILE_OFFSETS),
            },
            image: self.clone(),
        }
    }

    /// Stored size of tile `index`; strips at the bottom of a stripped image are shorter.
    fn tile_size(&self, index: u64) -> Size {
        self.grid()
            .stored_size(index)
            .unwrap_or(Size { w: 0, h: 0 })
    }

    /// File range of tile `index` of the table, `(0, 0)` when absent: a stored tile or
    /// strip, or the rows of a stored strip that a part of a split strip covers.
    fn location(&self, t: &TileTable, index: u64) -> (u64, u64) {
        // an index past the table (it never is: the grid sized it) reads as absent
        let entry = |i: u64| {
            let i = saturating_usize(i);
            t.offsets.get(i).zip(t.counts.get(i)).map(|(&o, &n)| (o, n))
        };
        if self.tiled || self.strip_rows == self.tile.h {
            return entry(index).unwrap_or((0, 0));
        }
        let y = index.saturating_mul(u64::from(self.tile.h));
        let strip = y / u64::from(self.strip_rows);
        let Some((off, len)) = entry(strip) else {
            return (0, 0);
        };
        let row = self
            .width
            .saturating_mul(u64::from(self.samples.per_pixel))
            .saturating_mul(u64::from(self.samples.bits) / 8);
        let rows = u64::from(self.tile_size(index).h);
        let start = (y - strip * u64::from(self.strip_rows)).checked_mul(row);
        match (start, start.and_then(|s| off.checked_add(s))) {
            // rows past the end of a short strip read as absent
            (Some(s), Some(at)) if off != 0 && s < len => {
                (at, rows.saturating_mul(row).min(len - s))
            }
            _ => (0, 0),
        }
    }
}

/// Where each tile is: the image's two arrays, loaded once per slide.
struct TileTable {
    offsets: Vec<u64>,
    counts: Vec<u64>,
}

/// The tiles of one TIFF image.
struct TiffIndex {
    blob: BlobId,
    table: TableId,
    image: TiffImage,
}

impl TiffIndex {
    /// Loads the image's two arrays, one need round for both when the bytes are not at hand.
    fn load(&self, t: &Tables<'_>) -> std::result::Result<(TileTable, usize), PlanError> {
        let n = self
            .image
            .stored_count(self.image.ifd)
            .map_err(PlanError::Fail)?;
        // the n entries the grid uses (every plane's), not what the entry claims to hold
        let array = |e: Option<Entry>| -> std::result::Result<IntArray, PlanError> {
            let e = e.filter(|e| e.count >= n).ok_or_else(|| {
                PlanError::Fail(damaged(format!(
                    "TIFF directory {}: fewer tile offsets than its {n} tiles",
                    self.image.ifd
                )))
            })?;
            self.image.endian.int_array(&e, n).map_err(PlanError::Fail)
        };
        let (offsets, counts) = (array(self.image.offsets)?, array(self.image.counts)?);
        // the table's weight against the slide's `tile_table_bytes` before it is allocated,
        // and before the read
        t.within(n.saturating_mul(16))?;
        let (offsets, counts) = (self.values(t, &offsets, n), self.values(t, &counts, n));
        let (offsets, counts) = match (offsets, counts) {
            (Ok(o), Ok(c)) => (o, c),
            (Err(PlanError::Need(a)), Err(PlanError::Need(b))) => {
                let mut wants = a.wants;
                wants.extend(b.wants);
                return Err(PlanError::Need(Need { wants }));
            }
            (Err(e), _) | (_, Err(e)) => return Err(e),
        };
        // an offset and a length a tile, against the slide's `tile_table_bytes` in `Tables`
        let weight = saturating_usize(n.saturating_mul(16));
        Ok((TileTable { offsets, counts }, weight))
    }

    fn values(
        &self,
        t: &Tables<'_>,
        array: &IntArray,
        n: u64,
    ) -> std::result::Result<Vec<u64>, PlanError> {
        match array {
            IntArray::Inline(v) => Ok(v.clone()),
            IntArray::At { range, typ } => {
                let bytes = t.bytes(self.blob, range.clone())?;
                let mut out = Vec::with_capacity(saturating_usize(n));
                self.image.endian.ints_into(*typ, &bytes, &mut out);
                Ok(out)
            }
        }
    }
}

/// The tiles a TIFF image holds, as data regions.
struct TiffRegions {
    index: TiffIndex,
    tile_bytes: u64,
}

impl DataRegions for TiffRegions {
    fn regions(&self, t: &Tables<'_>) -> std::result::Result<Vec<Region>, PlanError> {
        let table = t.parsed::<TileTable>(self.index.table, |t| self.index.load(t))?;
        let img = &self.index.image;
        let extent = img.grid().extent;
        Ok(img.held(&table, self.tile_bytes).unwrap_or_else(|| {
            vec![Region {
                x: 0,
                y: 0,
                width: extent.w,
                height: extent.h,
            }]
        }))
    }
}

impl ChunkIndex for TiffIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        // one table taken for the whole call, not one per chunk
        let table = t.parsed::<TileTable>(self.table, |t| self.load(t))?;
        let img = &self.image;
        let per_plane = img.stored_grid().chunks().unwrap_or(0);
        for &index in chunks {
            let mut ranges = SmallVec::new();
            let mut held = true;
            let stored = img.stored_index(index);
            for p in 0..u64::from(img.planes) {
                let i = stored.saturating_add(p.saturating_mul(per_plane));
                let (off, len) = img.location(&table, i);
                // offset 0 or count 0: the file does not hold the tile
                if off == 0 || len == 0 {
                    held = false;
                    break;
                }
                let Some(end) = off.checked_add(len) else {
                    return Err(PlanError::Fail(damaged(format!(
                        "tile {i} at {off} of {len} bytes past the end of a file"
                    ))));
                };
                ranges.push(off..end);
            }
            out.push(held.then(|| Loc {
                blob: self.blob,
                ranges,
                codec: 0,
                size: img.tile_size(index),
            }));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{ops::Range, sync::Arc};

    use bytes::Bytes;
    use rstest::rstest;

    use super::super::testutil::{self, Dir, V};
    use super::*;
    use crate::core::{
        chunk::SlideId,
        io::{BoxFut, MemBlob, Version},
        limits::Limits,
        plan::MetaCache,
        size::ByteSize,
        task::block_on,
    };

    /// An uncompressed 8-bit RGB image of one strip of `rps` rows (all rows when `None`).
    fn strip_dir(w: u32, h: u32, rps: Option<u32>) -> Dir {
        let mut d = vec![
            (tag::IMAGE_WIDTH, V::Long(vec![w])),
            (tag::IMAGE_LENGTH, V::Long(vec![h])),
            (tag::BITS_PER_SAMPLE, V::Short(vec![8, 8, 8])),
            (tag::COMPRESSION, V::Short(vec![1])),
            (tag::PHOTOMETRIC, V::Short(vec![2])),
            (tag::SAMPLES_PER_PIXEL, V::Short(vec![3])),
            (tag::STRIP_OFFSETS, V::At(vec![0])),
            (
                tag::STRIP_BYTE_COUNTS,
                V::Long(vec![w.wrapping_mul(h).wrapping_mul(3)]),
            ),
        ];
        if let Some(r) = rps {
            d.push((tag::ROWS_PER_STRIP, V::Long(vec![r])));
        }
        d
    }

    /// `d` with `t` set to `v`, or removed (`None`).
    fn set(mut d: Dir, t: u16, v: Option<V>) -> Dir {
        d.retain(|(g, _)| *g != t);
        if let Some(v) = v {
            d.push((t, v));
        }
        d
    }

    fn image(d: Dir) -> TiffImage {
        let (f, t) = testutil::open(&[d], &[]);
        block_on(TiffImage::new(&t, &f, 0)).unwrap()
    }

    /// Directories refused at open, with the reason.
    #[rstest]
    #[case::zero_width(tag::IMAGE_WIDTH, Some(V::Long(vec![0])), "TIFF directory 0: empty image")]
    #[case::no_height(tag::IMAGE_LENGTH, None, "TIFF directory 0: empty image")]
    #[case::wider_than_any_level(tag::IMAGE_WIDTH, Some(V::Long(vec![u32::MAX])), "TIFF directory 0: 4294967295x4 pixels")]
    #[case::taller_than_any_level(tag::IMAGE_LENGTH, Some(V::Long(vec![(1 << 31) + 1])), "TIFF directory 0: 4x2147483649 pixels")]
    #[case::zero_rows_per_strip(tag::ROWS_PER_STRIP, Some(V::Long(vec![0])), "TIFF directory 0: zero tile size")]
    #[case::wide_compression(tag::COMPRESSION, Some(V::Long(vec![70_000])), "TIFF tag 259: 70000 out of range")]
    #[case::unknown_compression(tag::COMPRESSION, Some(V::Short(vec![99])), "compression 99")]
    #[case::four_bits(tag::BITS_PER_SAMPLE, Some(V::Short(vec![4, 4, 4])), "4 bits per sample")]
    #[case::float_samples(tag::SAMPLE_FORMAT, Some(V::Short(vec![3, 3, 3])), "non-integer samples")]
    #[case::separate_planes(tag::PLANAR_CONFIG, Some(V::Short(vec![2])), "TIFF: unsupported directory 0: separate planes")]
    #[case::cmyk(tag::PHOTOMETRIC, Some(V::Short(vec![5])), "photometric 5 samples")]
    #[case::two_samples(tag::SAMPLES_PER_PIXEL, Some(V::Short(vec![2])), "2 samples per pixel")]
    #[case::too_many_samples(tag::SAMPLES_PER_PIXEL, Some(V::Short(vec![u16::MAX])), "65535 samples per pixel")]
    #[case::fp_predictor(tag::PREDICTOR, Some(V::Short(vec![3])), "floating-point predictor")]
    fn refused_directories(#[case] t: u16, #[case] v: Option<V>, #[case] msg: &str) {
        let (f, tiff) = testutil::open(&[set(strip_dir(4, 4, Some(4)), t, v)], &[]);
        let e = block_on(TiffImage::new(&tiff, &f, 0)).expect_err("refused");
        assert!(e.to_string().contains(msg), "{e}");
    }

    /// A directory index past the file's directories is refused.
    #[rstest]
    #[case(0)]
    #[case(1)]
    #[case(3)]
    #[case(usize::MAX)]
    fn directories_out_of_range(#[case] index: usize) {
        let (f, tiff) = testutil::open(&[], &[]);
        let e = block_on(TiffImage::new(&tiff, &f, index)).expect_err("refused");
        assert_eq!(
            e.to_string(),
            damaged(format!("TIFF directory {index} of 0")).to_string()
        );
    }

    /// A tiled directory without a usable tile height: absent, zero, or a LONG8 in a classic
    /// TIFF (out of line there, so no value).
    #[rstest]
    #[case::no_tile_length(None)]
    #[case::zero_tile_length(Some(V::Short(vec![0])))]
    #[case::tile_length_past_u32(Some(V::Raw(16, 1, (1u64 << 32).to_le_bytes().to_vec())))]
    fn tiles_of_no_height(#[case] tl: Option<V>) {
        let d = set(
            strip_dir(4, 4, None),
            tag::TILE_WIDTH,
            Some(V::Short(vec![16])),
        );
        let (f, tiff) = testutil::open(&[set(d, tag::TILE_LENGTH, tl)], &[]);
        let e = block_on(TiffImage::new(&tiff, &f, 0)).expect_err("refused");
        assert_eq!(
            e.to_string(),
            damaged("TIFF directory 0: zero tile size".into()).to_string()
        );
    }

    /// Strips: rows per strip absent or past the height are the whole height; the grid's rows,
    /// and the bottom strip shorter.
    #[rstest]
    #[case::one_strip(None, 7)]
    #[case::rows_of_3(Some(3), 3)]
    #[case::more_rows_than_the_image(Some(100), 7)]
    #[case::u32_max(Some(u32::MAX), 7)]
    #[case::one(Some(1), 1)]
    fn rows_per_strip(#[case] rps: Option<u32>, #[case] rows: u32) {
        let img = image(strip_dir(5, 7, rps));
        assert!(!img.tiled);
        assert_eq!((img.tile, img.strip_rows), (Size { w: 5, h: rows }, rows));
        let grid = img.grid();
        assert_eq!(grid.rows(), 7u64.div_ceil(u64::from(rows)));
        let last = grid.rows() - 1;
        let last_h = 7 - u32::try_from(last).unwrap() * rows;
        assert_eq!(
            img.tile_size(last),
            Size {
                w: 5,
                h: last_h.min(rows)
            }
        );
        assert_eq!(img.tile_size(0), Size { w: 5, h: rows });
    }

    /// Separate planes read as three grey planes when the reader accepts them; with one sample a
    /// pixel a planar configuration of 2 means nothing.
    #[test]
    fn separate_rgb_planes() {
        let d = set(
            strip_dir(4, 4, None),
            tag::PLANAR_CONFIG,
            Some(V::Short(vec![2])),
        );
        let (f, tiff) = testutil::open(&[d], &[]);
        let img = block_on(TiffImage::with_planes(&tiff, &f, 0)).unwrap();
        assert_eq!(img.planes, 3);
        assert_eq!((img.photometric, img.samples.per_pixel), (1, 1));
        assert_eq!(img.samples.photometric, 1);
        // each tile three grey planes of the image's codec
        let Codec::Planes(plane) = img.codec() else {
            panic!("separate planes");
        };
        let Codec::Samples(spec) = &*plane else {
            panic!("uncompressed samples");
        };
        assert_eq!((spec.samples.per_pixel, spec.samples.photometric), (1, 1));
        let d = set(
            strip_dir(4, 4, None),
            tag::PLANAR_CONFIG,
            Some(V::Short(vec![2])),
        );
        let d = set(d, tag::SAMPLES_PER_PIXEL, Some(V::Short(vec![1])));
        let d = set(d, tag::BITS_PER_SAMPLE, Some(V::Short(vec![8])));
        let d = set(d, tag::PHOTOMETRIC, Some(V::Short(vec![1])));
        let (f, tiff) = testutil::open(&[d], &[]);
        let img = block_on(TiffImage::new(&tiff, &f, 0)).unwrap();
        assert_eq!(img.planes, 1);
        assert!(matches!(img.codec(), Codec::Samples(_)));
    }

    /// Separate planes other than three 8-bit RGB planes, refused even by `with_planes`.
    #[rstest]
    #[case::four_samples(tag::SAMPLES_PER_PIXEL, V::Short(vec![4]), "separate planes: 4 samples of 8 bits, photometric 2, compression 1")]
    #[case::sixteen_bits(tag::BITS_PER_SAMPLE, V::Short(vec![16, 16, 16]), "separate planes: 3 samples of 16 bits, photometric 2, compression 1")]
    #[case::ycbcr(tag::PHOTOMETRIC, V::Short(vec![6]), "separate planes: 3 samples of 8 bits, photometric 6, compression 1")]
    #[case::jpeg_2000(tag::COMPRESSION, V::Short(vec![33005]), "separate planes: 3 samples of 8 bits, photometric 2, compression 33005")]
    #[case::aperio_ycbcr(tag::COMPRESSION, V::Short(vec![33003]), "separate planes: 3 samples of 8 bits, photometric 2, compression 33003")]
    #[case::jpeg_2000_rgb(tag::COMPRESSION, V::Short(vec![34712]), "separate planes: 3 samples of 8 bits, photometric 2, compression 34712")]
    fn separate_planes_refused(#[case] t: u16, #[case] v: V, #[case] msg: &str) {
        let d = set(
            strip_dir(4, 4, None),
            tag::PLANAR_CONFIG,
            Some(V::Short(vec![2])),
        );
        let (f, tiff) = testutil::open(&[set(d, t, Some(v))], &[]);
        let e = block_on(TiffImage::with_planes(&tiff, &f, 0)).expect_err("refused");
        assert!(e.to_string().contains(msg), "{e}");
    }

    /// JPEG with photometric interpretations it cannot hold.
    #[rstest]
    #[case(0, true)]
    #[case(1, true)]
    #[case(2, true)]
    #[case(3, false)]
    #[case(5, false)]
    #[case(6, true)]
    #[case(8, false)]
    fn jpeg_photometrics(#[case] photometric: u16, #[case] ok: bool) {
        let d = set(
            strip_dir(4, 4, None),
            tag::COMPRESSION,
            Some(V::Short(vec![7])),
        );
        let (f, tiff) = testutil::open(
            &[set(d, tag::PHOTOMETRIC, Some(V::Short(vec![photometric])))],
            &[],
        );
        match block_on(TiffImage::new(&tiff, &f, 0)) {
            Ok(img) => {
                assert!(ok, "photometric {photometric} opened");
                assert_eq!(img.jpeg_tables, None);
            }
            Err(e) => {
                assert!(!ok, "{e}");
                assert!(
                    e.to_string()
                        .contains(&format!("JPEG with photometric {photometric}")),
                    "{e}"
                );
            }
        }
    }

    /// JPEG tables are kept for a JPEG image only.
    #[test]
    fn jpeg_tables_of_jpeg_images() {
        let tables = V::Raw(7, 6, vec![0xff, 0xd8, 1, 2, 0xff, 0xd9]);
        let d = set(
            strip_dir(4, 4, None),
            tag::COMPRESSION,
            Some(V::Short(vec![7])),
        );
        let img = image(set(d, tag::JPEG_TABLES, Some(tables.clone())));
        assert_eq!(
            img.jpeg_tables,
            Some(vec![0xff, 0xd8, 1, 2, 0xff, 0xd9].into())
        );
        let img = image(set(strip_dir(4, 4, None), tag::JPEG_TABLES, Some(tables)));
        assert_eq!(img.jpeg_tables, None);
    }

    /// JPEG tables larger than any stream defines are refused; the copies of an image, one for
    /// each use of a level, share its tables.
    #[rstest]
    #[case::at_the_limit(MAX_JPEG_TABLES, true)]
    #[case::one_over(MAX_JPEG_TABLES + 1, false)]
    fn jpeg_tables_are_bounded_and_shared(#[case] n: usize, #[case] ok: bool) {
        let d = set(
            strip_dir(4, 4, None),
            tag::COMPRESSION,
            Some(V::Short(vec![7])),
        );
        let tables = V::Raw(7, u32::try_from(n).unwrap(), vec![0; n]);
        let (f, t) = testutil::open(&[set(d, tag::JPEG_TABLES, Some(tables))], &[]);
        match block_on(TiffImage::new(&t, &f, 0)) {
            Ok(img) => {
                assert!(ok);
                let Codec::Jpeg { tables, .. } = img.codec() else {
                    panic!("not JPEG");
                };
                assert_eq!(
                    tables.unwrap().as_ptr(),
                    img.jpeg_tables.as_ref().unwrap().as_ptr()
                );
            }
            Err(e) => {
                assert!(!ok);
                assert!(e.to_string().contains("JPEG tables of 65537 bytes"), "{e}");
            }
        }
    }

    /// Samples of different sizes in one pixel are refused (libtiff refuses them too); values
    /// past the samples of a pixel are not looked at.
    #[rstest]
    #[case::same(vec![8, 8, 8], true)]
    #[case::third_differs(vec![8, 8, 16], false)]
    #[case::first_differs(vec![16, 8, 8], false)]
    #[case::two_values_differing(vec![8, 16], false)]
    #[case::extra_value_ignored(vec![8, 8, 8, 16], true)]
    #[case::one_value(vec![8], true)]
    fn bits_per_sample_differing(#[case] bits: Vec<u16>, #[case] ok: bool) {
        let d = set(
            strip_dir(4, 4, None),
            tag::BITS_PER_SAMPLE,
            Some(V::Short(bits)),
        );
        let (f, tiff) = testutil::open(&[d], &[]);
        match block_on(TiffImage::new(&tiff, &f, 0)) {
            Ok(img) => {
                assert!(ok, "opened");
                assert_eq!(img.samples.bits, 8);
            }
            Err(e) => {
                assert!(!ok, "{e}");
                assert!(
                    e.to_string()
                        .contains("directory 0: BitsPerSample differing between samples"),
                    "{e}"
                );
            }
        }
    }

    /// YCbCr subsampling as read: a short tag padded with 0 (refused later by the samples
    /// check), values clamped to u16, the default when absent.
    #[rstest]
    #[case::absent(None, Ok([2, 2]))]
    #[case::one_value(Some(V::Short(vec![2])), Ok([2, 0]))]
    #[case::three_values(Some(V::Short(vec![1, 2, 4])), Ok([1, 2]))]
    #[case::long_clamped(Some(V::Long(vec![70_000, 1])), Ok([65535, 1]))]
    #[case::empty(Some(V::Raw(3, 0, vec![])), Ok([0, 0]))]
    #[case::text(Some(V::Ascii("2 2".into())), Ok([2, 2]))]
    fn ycbcr_subsampling(#[case] v: Option<V>, #[case] want: std::result::Result<[u16; 2], &str>) {
        let d = set(strip_dir(4, 4, None), tag::YCBCR_SUBSAMPLING, v);
        let (f, tiff) = testutil::open(&[d], &[]);
        let y = block_on(ycbcr_tags(&tiff, &f, &tiff.ifds[0]));
        assert_eq!(
            y.map(|y| y.subsampling).map_err(|e| e.to_string()),
            want.map_err(String::from)
        );
    }

    /// YCbCr coefficients and references: a wrong count refused, a zero denominator infinite.
    #[test]
    fn ycbcr_coefficient_counts() {
        let d = set(
            strip_dir(4, 4, None),
            tag::YCBCR_COEFFICIENTS,
            Some(V::Rational(vec![(299, 1000), (587, 1000)])),
        );
        let (f, tiff) = testutil::open(&[d], &[]);
        let e = block_on(ycbcr_tags(&tiff, &f, &tiff.ifds[0])).unwrap_err();
        assert_eq!(
            e.to_string(),
            damaged("tag 529: 2 values, not 3".into()).to_string()
        );
        let d = set(
            strip_dir(4, 4, None),
            tag::YCBCR_COEFFICIENTS,
            Some(V::Rational(vec![(299, 1000), (587, 1000), (114, 1000)])),
        );
        let d = set(
            d,
            tag::REFERENCE_BLACK_WHITE,
            Some(V::Rational(vec![
                (0, 1),
                (255, 1),
                (128, 1),
                (255, 1),
                (128, 1),
                (255, 0),
            ])),
        );
        let (f, tiff) = testutil::open(&[d], &[]);
        let y = block_on(ycbcr_tags(&tiff, &f, &tiff.ifds[0])).unwrap();
        assert_eq!(y.coefficients, [0.299, 0.587, 0.114]);
        assert_eq!(y.reference[..5], [0.0, 255.0, 128.0, 255.0, 128.0]);
        assert_eq!(y.reference[5], f32::INFINITY);
        assert_eq!(y.subsampling, [2, 2]);
        // five references: refused
        let d = set(
            strip_dir(4, 4, None),
            tag::REFERENCE_BLACK_WHITE,
            Some(V::Rational(vec![(0, 1); 5])),
        );
        let (f, tiff) = testutil::open(&[d], &[]);
        let e = block_on(ycbcr_tags(&tiff, &f, &tiff.ifds[0])).unwrap_err();
        assert_eq!(
            e.to_string(),
            damaged("tag 532: 5 values, not 6".into()).to_string()
        );
    }

    /// The YCbCr tags are read at open for an uncompressed or LZW YCbCr image only: a short
    /// subsampling there fails the samples check, and is not read for JPEG.
    #[test]
    fn ycbcr_tags_read_at_open() {
        let d = set(
            strip_dir(4, 4, None),
            tag::PHOTOMETRIC,
            Some(V::Short(vec![6])),
        );
        let short = set(d.clone(), tag::YCBCR_SUBSAMPLING, Some(V::Short(vec![2])));
        let (f, tiff) = testutil::open(std::slice::from_ref(&short), &[]);
        let e = block_on(TiffImage::new(&tiff, &f, 0)).expect_err("refused");
        assert!(e.to_string().contains("YCbCr subsampling [2, 0]"), "{e}");
        let img = image(set(d, tag::YCBCR_SUBSAMPLING, Some(V::Short(vec![1, 1]))));
        assert_eq!(img.samples.ycbcr.subsampling, [1, 1]);
        let jpeg = set(short, tag::COMPRESSION, Some(V::Short(vec![7])));
        let img = image(jpeg);
        assert_eq!(img.samples.ycbcr.subsampling, Ycbcr::DEFAULT.subsampling);
    }

    /// Codec of each compression, with the tile as the largest frame.
    #[rstest]
    #[case::jpeg_rgb(7, 2, "jpeg-rgb")]
    #[case::jpeg_ycbcr(7, 6, "jpeg-ycbcr")]
    #[case::jpeg_grey(7, 1, "jpeg-auto")]
    #[case::jpeg_white_is_zero(7, 0, "jpeg-invert")]
    #[case::aperio_ycbcr(33003, 2, "j2k-ycbcr")]
    #[case::aperio_rgb(33005, 2, "j2k-rgb")]
    #[case::lzw(5, 2, "samples-5")]
    fn codecs(#[case] compression: u16, #[case] photometric: u16, #[case] want: &str) {
        let d = set(
            set(
                testutil::tiled_rgb(32, 32, 16, 16, vec![1; 4]),
                tag::COMPRESSION,
                Some(V::Short(vec![compression])),
            ),
            tag::PHOTOMETRIC,
            Some(V::Short(vec![photometric])),
        );
        let img = image(d);
        let tile = FrameRule::Within(Size { w: 16, h: 16 });
        let got = match img.codec() {
            Codec::Jpeg {
                color,
                invert,
                frame,
                ..
            } if frame == tile => match (color, invert) {
                (JpegColor::Rgb, false) => "jpeg-rgb".to_string(),
                (JpegColor::YCbCr, false) => "jpeg-ycbcr".to_string(),
                (JpegColor::Auto, false) => "jpeg-auto".to_string(),
                (JpegColor::Auto, true) => "jpeg-invert".to_string(),
                other => format!("{other:?}"),
            },
            Codec::J2k { color, frame } if frame == tile => match color {
                J2kColor::YCbCr => "j2k-ycbcr".to_string(),
                J2kColor::Rgb => "j2k-rgb".to_string(),
                J2kColor::YCbCrUnlessTransformed => "j2k-unless".to_string(),
            },
            Codec::Samples(s) => format!("samples-{}", s.compression),
            _ => "other".to_string(),
        };
        assert_eq!(got, want);
    }

    /// The bytes of a [`MemBlob`], never at hand: every table read is a need, as on a store.
    struct Remote(MemBlob);

    impl Blob for Remote {
        fn len(&self) -> u64 {
            self.0.len()
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
            None
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            why: Access,
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            self.0.get(ranges, why)
        }
    }

    /// A tiled 32 x 32 image of four 16-pixel tiles whose table is out of line, at `counts`
    /// bytes each; tile 2 has offset 0.
    fn tiled(counts: Vec<u32>) -> (MemBlob, TiffImage) {
        let mut d = testutil::tiled_rgb(32, 32, 16, 16, counts);
        d = set(
            d,
            tag::TILE_OFFSETS,
            Some(V::AtOr0(vec![Some(100), Some(200), None, Some(400)])),
        );
        let (f, t) = testutil::open(&[d], &[0u8; 500]);
        let img = block_on(TiffImage::new(&t, &f, 0)).unwrap();
        (f, img)
    }

    fn locate(
        img: &TiffImage,
        blobs: &[Arc<dyn Blob>],
        cache: &MetaCache,
        chunks: &[u64],
    ) -> std::result::Result<Vec<Option<Loc>>, PlanError> {
        let level = img.level(BlobId(0), 0, 0, 1.0);
        let Layout::Grid { index, .. } = &level.layout else {
            panic!("a grid");
        };
        let limits = Limits::DEFAULT;
        let t = Tables::new(blobs, cache, SlideId(1), &limits);
        let mut out = Vec::new();
        index.locate_many(chunks, &t, &mut out).map(|()| out)
    }

    /// Tiles at offset 0 are not stored; the others are where the table says, with the tile's
    /// size. On a store both arrays are asked in one need.
    #[test]
    #[allow(clippy::single_range_in_vec_init, reason = "one range a tile")]
    fn tiles_are_located_from_the_table() {
        let (f, img) = tiled(vec![10, 20, 30, 40]);
        let local: Vec<Arc<dyn Blob>> = vec![Arc::new(f.clone())];
        let cache = MetaCache::new(1 << 20);
        let got = locate(&img, &local, &cache, &[0, 1, 2, 3]).unwrap();
        let ranges: Vec<Option<Vec<Range<u64>>>> = got
            .iter()
            .map(|l| l.as_ref().map(|l| l.ranges.to_vec()))
            .collect();
        let extra = img_extra(&f);
        assert_eq!(
            ranges,
            [
                Some(vec![extra + 100..extra + 110]),
                Some(vec![extra + 200..extra + 220]),
                None,
                Some(vec![extra + 400..extra + 440]),
            ]
        );
        assert_eq!(got[0].as_ref().unwrap().size, Size { w: 16, h: 16 });
        let remote: Vec<Arc<dyn Blob>> = vec![Arc::new(Remote(f))];
        match locate(&img, &remote, &MetaCache::new(1 << 20), &[0]) {
            Err(PlanError::Need(n)) => assert_eq!(n.wants.len(), 2, "{n:?}"),
            other => panic!("{other:?}"),
        }
    }

    /// Where the extra bytes of [`tiled`] start: the offset of its first tile, less 100.
    fn img_extra(f: &MemBlob) -> u64 {
        let t = block_on(Tiff::open(f, &Limits::DEFAULT)).unwrap().unwrap();
        let ifd = &t.ifds[0];
        let e = t.entry(ifd, tag::TILE_OFFSETS).unwrap();
        let mut out = Vec::new();
        let mut raw = Vec::new();
        block_on(t.u64s_range(f, &e, 0, 1, &mut raw, &mut out)).unwrap();
        out[0] - 100
    }

    /// The tables of the slide are held to `tile_table_bytes` through `Tables`.
    #[test]
    fn a_table_past_the_slides_budget_is_refused() {
        let (f, img) = tiled(vec![10, 20, 30, 40]);
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(f)];
        let cache = MetaCache::new(1 << 20);
        let level = img.level(BlobId(0), 0, 0, 1.0);
        let Layout::Grid { index, .. } = &level.layout else {
            panic!("a grid");
        };
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(63),
            ..Limits::DEFAULT
        };
        let t = Tables::new(&blobs, &cache, SlideId(1), &limits);
        let mut out = Vec::new();
        let got = index.locate_many(&[0], &t, &mut out);
        assert!(matches!(got, Err(PlanError::Fail(_))), "{got:?}");
    }

    /// A table past the budget is refused before its bytes are asked for or allocated: on a
    /// store, no need round comes first (invariant I8).
    #[test]
    fn a_table_past_the_budget_is_refused_before_it_is_read() {
        let (f, img) = tiled(vec![10, 20, 30, 40]);
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Remote(f))];
        let cache = MetaCache::new(1 << 20);
        let level = img.level(BlobId(0), 0, 0, 1.0);
        let Layout::Grid { index, .. } = &level.layout else {
            panic!("a grid");
        };
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(63),
            ..Limits::DEFAULT
        };
        let t = Tables::new(&blobs, &cache, SlideId(1), &limits);
        let mut out = Vec::new();
        let got = index.locate_many(&[0], &t, &mut out);
        assert!(matches!(got, Err(PlanError::Fail(_))), "{got:?}");
    }

    /// Split strips: each part is the rows of its stored strip, absent past a short strip.
    /// 4 x 15 RGB pixels (12-byte rows) in strips of 10 rows (two: 10 and 5 rows), parts of 2.
    #[rstest]
    #[case::first_part(0, [100, 900], [120, 120], (100, 24))]
    #[case::second_part(1, [100, 900], [120, 120], (124, 24))]
    #[case::second_strip(5, [100, 900], [120, 72], (900, 24))]
    #[case::the_last_row(7, [100, 900], [120, 72], (948, 12))]
    #[case::past_a_short_strip(7, [100, 900], [120, 40], (0, 0))]
    #[case::absent_strip(6, [100, 0], [120, 120], (0, 0))]
    #[case::first(0, [1000, 5000], [120, 60], (1000, 24))]
    #[case::last_of_strip_0(4, [1000, 5000], [120, 60], (1096, 24))]
    #[case::first_of_strip_1(5, [1000, 5000], [120, 60], (5000, 24))]
    #[case::last_row_alone(7, [1000, 5000], [120, 60], (5048, 12))]
    #[case::short_strip_cut(6, [1000, 5000], [120, 30], (5024, 6))]
    #[case::short_strip_past(7, [1000, 5000], [120, 30], (0, 0))]
    #[case::absent_first_strip(1, [0, 5000], [120, 60], (0, 0))]
    #[case::empty_strip(6, [1000, 5000], [120, 0], (0, 0))]
    #[case::offset_wrapping(1, [u64::MAX - 5, 5000], [120, 60], (0, 0))]
    #[case::offset_at_the_top(0, [u64::MAX - 5, 5000], [120, 60], (u64::MAX - 5, 24))]
    #[case::past_the_table(20, [1000, 5000], [120, 60], (0, 0))]
    fn split_strip_locations(
        #[case] index: u64,
        #[case] offsets: [u64; 2],
        #[case] counts: [u64; 2],
        #[case] want: (u64, u64),
    ) {
        let mut img = image(strip_dir(4, 15, Some(10)));
        img.split_strips(8).unwrap();
        assert_eq!((img.tile.h, img.strip_rows, img.grid().rows()), (2, 10, 8));
        let t = TileTable {
            offsets: offsets.to_vec(),
            counts: counts.to_vec(),
        };
        assert_eq!(img.location(&t, index), want);
    }

    /// 16-bit samples: rows of twice the bytes.
    #[test]
    fn split_strip_locations_of_16_bit_samples() {
        let d = set(
            strip_dir(4, 15, Some(10)),
            tag::BITS_PER_SAMPLE,
            Some(V::Short(vec![16, 16, 16])),
        );
        let mut img = image(d);
        img.split_strips(8).unwrap();
        let t = TileTable {
            offsets: vec![1000, 5000],
            counts: vec![240, 120],
        };
        assert_eq!(img.location(&t, 1), (1048, 48));
        assert_eq!(img.location(&t, 7), (5096, 24));
    }

    /// Uncompressed strips cut into parts of at most `max` pixels, never across a stored strip.
    #[rstest]
    #[case::small_enough(4, 4, None, 16, Ok(4))]
    #[case::one_strip_halves(4, 10, None, 8, Ok(2))]
    #[case::one_strip_uneven(4, 10, None, 12, Ok(3))]
    #[case::strips_of_10_by_3_then_2(4, 20, Some(10), 12, Ok(2))]
    #[case::strips_of_10_by_7_then_5(4, 20, Some(10), 28, Ok(5))]
    #[case::strips_of_7_prime(4, 21, Some(7), 24, Ok(1))]
    #[case::row_over_the_limit(100, 3, None, 50, Ok(1))]
    #[case::too_many_parts(1 << 21, 1 << 27, None, 1 << 20, Err("TIFF directory 0: too many strips"))]
    #[case::just_enough_parts(1 << 21, 1 << 26, None, 1 << 20, Ok(1))]
    fn split_strips_parts(
        #[case] w: u32,
        #[case] h: u32,
        #[case] rps: Option<u32>,
        #[case] max: u64,
        #[case] want: std::result::Result<u32, &str>,
    ) {
        let mut img = image(strip_dir(w, h, rps));
        let rows = img.strip_rows;
        match want {
            Ok(part) => {
                img.split_strips(max).unwrap();
                assert_eq!(img.tile.h, part);
                assert_eq!(img.strip_rows, rows, "the stored strips stay");
                if h > rows {
                    assert_eq!(rows % part, 0, "parts within a strip");
                }
            }
            Err(msg) => {
                let e = img.split_strips(max).unwrap_err();
                assert_eq!(e.to_string(), damaged(msg.into()).to_string());
                assert_eq!(img.tile.h, rows, "left as stored");
            }
        }
    }

    /// Strips that are not cut: compressed, YCbCr, separate planes; tiles neither.
    #[test]
    fn split_strips_leaves_others() {
        let d = set(
            strip_dir(64, 64, None),
            tag::COMPRESSION,
            Some(V::Short(vec![8])),
        );
        let mut img = image(d);
        img.split_strips(16).unwrap();
        assert_eq!(img.tile.h, 64);
        let d = set(
            strip_dir(64, 64, None),
            tag::PHOTOMETRIC,
            Some(V::Short(vec![6])),
        );
        let mut img = image(set(d, tag::YCBCR_SUBSAMPLING, Some(V::Short(vec![1, 1]))));
        img.split_strips(16).unwrap();
        assert_eq!(img.tile.h, 64);
        let d = set(
            strip_dir(64, 64, None),
            tag::PLANAR_CONFIG,
            Some(V::Short(vec![2])),
        );
        let (f, tiff) = testutil::open(&[d], &[]);
        let mut img = block_on(TiffImage::with_planes(&tiff, &f, 0)).unwrap();
        img.split_strips(16).unwrap();
        assert_eq!(img.tile.h, 64);
        let mut img = image(testutil::tiled_rgb(64, 64, 16, 16, vec![1; 16]));
        img.split_strips(16).unwrap();
        assert_eq!(img.tile.h, 16);
        // the same uncompressed RGB strip is cut
        let mut img = image(strip_dir(64, 64, None));
        img.split_strips(16 * 64).unwrap();
        assert_eq!(img.tile.h, 16);
    }

    /// The image of the one directory `d`, its file (20 extra bytes), and where the extra
    /// bytes start.
    fn open_img(d: Dir) -> (MemBlob, TiffImage, u64) {
        let (bytes, at) = testutil::build(&[d], &[0; 20]);
        let f = MemBlob::new(bytes);
        let t = block_on(Tiff::open(&f, &Limits::DEFAULT)).unwrap().unwrap();
        let img = block_on(TiffImage::new(&t, &f, 0)).unwrap();
        (f, img, u64::from(at))
    }

    /// The data regions of `img`'s level over `f`, tiles of more than `tile_bytes` absent.
    fn regions_of(
        img: &TiffImage,
        f: &MemBlob,
        tile_bytes: u64,
    ) -> std::result::Result<Vec<Region>, PlanError> {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(f.clone())];
        let cache = MetaCache::new(1 << 20);
        let limits = Limits::DEFAULT;
        let t = Tables::new(&blobs, &cache, SlideId(1), &limits);
        img.regions(BlobId(0), 0, 0, tile_bytes).regions(&t)
    }

    /// File ranges of `chunks` of `img`'s level over `f`.
    fn ranges_of(img: &TiffImage, f: &MemBlob, chunks: &[u64]) -> Vec<Option<Vec<Range<u64>>>> {
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(f.clone())];
        locate(img, &blobs, &MetaCache::new(1 << 20), chunks)
            .unwrap()
            .into_iter()
            .map(|l| l.map(|l| l.ranges.to_vec()))
            .collect()
    }

    /// Which tiles a level holds: offset and length non-zero; a tile over `tile_bytes` counts as
    /// absent in the regions.
    #[test]
    #[allow(clippy::single_range_in_vec_init, reason = "one range a tile")]
    fn regions_and_empty_tiles_from_the_table() {
        // 3 x 2 tiles of 10 x 10, the last column and row cut (25 x 15)
        let d = set(
            testutil::tiled_rgb(25, 15, 10, 10, vec![5, 5, 0, 5, 5, 5]),
            tag::TILE_OFFSETS,
            Some(V::AtOr0(vec![
                None,
                Some(9),
                Some(9),
                Some(9),
                Some(9),
                Some(9),
            ])),
        );
        let (f, img, at) = open_img(d);
        // tile 0 lacks an offset, tile 2 a length: tiles 1, 3, 4, 5 touch
        let whole = Region {
            x: 0,
            y: 0,
            width: 25,
            height: 15,
        };
        assert_eq!(regions_of(&img, &f, 5).unwrap(), [whole]);
        let at = at + 9;
        assert_eq!(
            ranges_of(&img, &f, &[0, 1, 2]),
            [None, Some(vec![at..at + 5]), None]
        );
        // no tile held: no region
        let d = set(
            testutil::tiled_rgb(25, 15, 10, 10, vec![0; 6]),
            tag::TILE_OFFSETS,
            Some(V::AtOr0(vec![None; 6])),
        );
        let (f, img, _) = open_img(d);
        assert_eq!(regions_of(&img, &f, 5).unwrap(), []);
        // every tile held, one over `tile_bytes`: two groups
        let d = testutil::tiled_rgb(30, 10, 10, 10, vec![5, 6, 5]);
        let (f, img, _) = open_img(d);
        let r = |x, width| Region {
            x,
            y: 0,
            width,
            height: 10,
        };
        assert_eq!(regions_of(&img, &f, 6).unwrap(), [r(0, 30)]);
        assert_eq!(regions_of(&img, &f, 5).unwrap(), [r(0, 10), r(20, 10)]);
    }

    /// The regions read at open: `None` when every tile is held (not one region of the whole
    /// level: tiles 0 and 2 absent still group into one box of the level), else the regions of
    /// the read path; a tile over `tile_bytes` absent; a table past `tile_table_bytes`, short or
    /// out of the file refused before or as it is read.
    #[test]
    fn regions_read_at_open() {
        use crate::core::error::ErrorKind;
        let now = |d: Dir, limits: Limits| {
            let (bytes, _) = testutil::build(&[d], &[0; 20]);
            let f = MemBlob::new(bytes);
            let t = block_on(Tiff::open(&f, &Limits::DEFAULT)).unwrap().unwrap();
            let img = block_on(TiffImage::new(&t, &f, 0)).unwrap();
            let got = block_on(img.regions_now(&t, &f, &limits));
            let read = regions_of(&img, &f, limits.tile_bytes.as_bytes());
            (got, read)
        };
        let holes = set(
            testutil::tiled_rgb(25, 15, 10, 10, vec![5, 5, 0, 5, 5, 5]),
            tag::TILE_OFFSETS,
            Some(V::AtOr0(vec![
                None,
                Some(9),
                Some(9),
                Some(9),
                Some(9),
                Some(9),
            ])),
        );
        let (got, read) = now(holes, Limits::DEFAULT);
        assert_eq!(got.unwrap().unwrap(), read.unwrap());
        // every tile held
        let full = testutil::tiled_rgb(30, 10, 10, 10, vec![5, 6, 5]);
        let (got, _) = now(full.clone(), Limits::DEFAULT);
        assert_eq!(got.unwrap(), None);
        // one over `tile_bytes`
        let small = Limits {
            tile_bytes: ByteSize::bytes(5),
            ..Limits::DEFAULT
        };
        let (got, read) = now(full.clone(), small);
        let got = got.unwrap().unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got, read.unwrap());
        // 3 tiles, 48 bytes of table: one byte short of the limit refuses it
        let tight = Limits {
            tile_table_bytes: ByteSize::bytes(47),
            ..Limits::DEFAULT
        };
        let e = now(full.clone(), tight).0.unwrap_err();
        assert!(
            matches!(
                e,
                Error::LimitExceeded {
                    limit: Limit::TileTableBytes,
                    value: 48,
                    ..
                }
            ),
            "{e:?}"
        );
        // fewer offsets than tiles; offsets out of the file
        let short = set(full.clone(), tag::TILE_OFFSETS, Some(V::At(vec![0, 0])));
        let e = now(short, Limits::DEFAULT).0.unwrap_err();
        assert!(
            e.to_string()
                .contains("fewer tile offsets than its 3 tiles"),
            "{e}"
        );
        let out = set(
            full,
            tag::TILE_BYTE_COUNTS,
            Some(V::Raw(4, 3, 0xffff_0000u32.to_le_bytes().to_vec())),
        );
        let e = now(out, Limits::DEFAULT).0.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
    }

    /// With three planes a tile is held when the three are, and located as three ranges.
    #[test]
    fn regions_of_planes() {
        let d = set(
            testutil::tiled_rgb(20, 10, 10, 10, vec![1, 1, 1, 0, 1, 1]),
            tag::PLANAR_CONFIG,
            Some(V::Short(vec![2])),
        );
        let d = set(d, tag::TILE_OFFSETS, Some(V::At(vec![7; 6])));
        let (bytes, at) = testutil::build(&[d], &[0; 20]);
        let f = MemBlob::new(bytes);
        let tiff = block_on(Tiff::open(&f, &Limits::DEFAULT)).unwrap().unwrap();
        let img = block_on(TiffImage::with_planes(&tiff, &f, 0)).unwrap();
        assert_eq!(img.planes, 3);
        // two tiles; plane 1 of tile 1 absent
        assert_eq!(
            regions_of(&img, &f, 1).unwrap(),
            [Region {
                x: 0,
                y: 0,
                width: 10,
                height: 10
            }]
        );
        let at = u64::from(at) + 7;
        assert_eq!(
            ranges_of(&img, &f, &[0, 1]),
            [Some(vec![at..at + 1, at..at + 1, at..at + 1]), None]
        );
    }

    /// Tile tables: in the tile tags or (before TIFF 6.0) the strip tags, which libtiff reads as
    /// the same field; more entries than tiles, the first ones.
    #[test]
    #[allow(clippy::single_range_in_vec_init, reason = "one range a tile")]
    fn tile_tables_load_from_either_tag() {
        let d = testutil::tiled_rgb(32, 16, 16, 16, vec![48, 49]);
        let d = set(d, tag::TILE_OFFSETS, None);
        let d = set(d, tag::TILE_BYTE_COUNTS, None);
        let d = set(d, tag::STRIP_OFFSETS, Some(V::Long(vec![500, 600])));
        let d = set(d, tag::STRIP_BYTE_COUNTS, Some(V::Long(vec![48, 49])));
        let (f, img, _) = open_img(d);
        assert_eq!(
            ranges_of(&img, &f, &[0, 1]),
            [Some(vec![500..548]), Some(vec![600..649])]
        );
        // only the offsets in the strip tag
        let d = testutil::tiled_rgb(32, 16, 16, 16, vec![48, 49]);
        let d = set(d, tag::TILE_OFFSETS, None);
        let d = set(d, tag::STRIP_OFFSETS, Some(V::Long(vec![500, 600])));
        let (f, img, _) = open_img(d);
        assert_eq!(ranges_of(&img, &f, &[1]), [Some(vec![600..649])]);
        // the tile tags win over the strip tags
        let d = testutil::tiled_rgb(32, 16, 16, 16, vec![48, 49]);
        let d = set(d, tag::STRIP_OFFSETS, Some(V::Long(vec![500, 600])));
        let d = set(d, tag::STRIP_BYTE_COUNTS, Some(V::Long(vec![1, 1])));
        let (f, img, at) = open_img(d);
        assert_eq!(ranges_of(&img, &f, &[1]), [Some(vec![at + 1..at + 50])]);
        // more entries than tiles: the first ones
        let d = testutil::tiled_rgb(16, 16, 16, 16, vec![48, 49, 50]);
        let (f, img, at) = open_img(d);
        assert_eq!(ranges_of(&img, &f, &[0]), [Some(vec![at..at + 48])]);
        assert_eq!(regions_of(&img, &f, 48).unwrap().len(), 1);
    }

    /// Tables refused when the image is read: fewer entries than tiles, a table absent, too
    /// many tiles (the grid's, every plane's), each time it is asked.
    #[rstest]
    #[case::too_few_offsets(testutil::tiled_rgb(32, 32, 16, 16, vec![1, 1, 1]), "TIFF directory 0: fewer tile offsets than its 4 tiles")]
    #[case::no_counts(set(testutil::tiled_rgb(32, 32, 16, 16, vec![1; 4]), tag::TILE_BYTE_COUNTS, None), "TIFF directory 0: fewer tile offsets than its 4 tiles")]
    #[case::no_offsets(set(testutil::tiled_rgb(32, 32, 16, 16, vec![1; 4]), tag::TILE_OFFSETS, None), "TIFF directory 0: fewer tile offsets than its 4 tiles")]
    #[case::too_many_tiles(testutil::tiled_rgb(1 << 31, 1 << 31, 16, 16, vec![1]), "TIFF directory 0: too many tiles")]
    #[case::too_many_tiles_by_1(testutil::tiled_rgb(5, 13_421_773, 1, 1, vec![1]), "TIFF directory 0: too many tiles")]
    #[case::too_many_strips(strip_dir(4, (1 << 26) + 1, Some(1)), "TIFF directory 0: too many tiles")]
    fn tile_tables_refused(#[case] d: Dir, #[case] msg: &str) {
        let (f, img, _) = open_img(d);
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(f.clone())];
        let cache = MetaCache::new(1 << 20);
        for _ in 0..3 {
            match locate(&img, &blobs, &cache, &[0]) {
                Err(PlanError::Fail(e)) => {
                    assert_eq!(e.to_string(), damaged(msg.into()).to_string());
                }
                other => panic!("{other:?}"),
            }
        }
        match regions_of(&img, &f, u64::MAX) {
            Err(PlanError::Fail(e)) => assert_eq!(e.to_string(), damaged(msg.into()).to_string()),
            other => panic!("{other:?}"),
        }
    }

    /// The most tiles an image may declare are read: a grid of exactly `MAX_TILES` tiles (as a
    /// count, its table not read) passes the count.
    #[test]
    fn as_many_tiles_as_allowed() {
        let img = image(testutil::tiled_rgb(1 << 13, 1 << 13, 1, 1, vec![1]));
        assert_eq!(img.stored_count(0).unwrap(), MAX_TILES);
        let mut planes = img.clone();
        planes.planes = 3;
        let e = planes.stored_count(0).unwrap_err();
        assert_eq!(
            e.to_string(),
            damaged("TIFF directory 0: too many tiles".into()).to_string()
        );
        let mut img = image(strip_dir(4, 1 << 26, Some(1)));
        assert_eq!(img.stored_count(0).unwrap(), MAX_TILES);
        img.strip_rows = 2;
        assert_eq!(img.stored_count(0).unwrap(), MAX_TILES / 2);
    }
}
