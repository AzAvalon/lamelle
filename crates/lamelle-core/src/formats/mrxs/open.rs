//! Opening a MIRAX slide: `Slidedat.ini`, then `Index.dat` for the camera positions, the stored
//! images of each level and the pieces they are cut into, as OpenSlide places them.

use std::{
    collections::{BTreeMap, HashMap},
    io::Read,
    sync::Arc,
};

use smallvec::SmallVec;

use crate::{
    core::{
        error::{
            CodecName, CorruptKind, Error, ErrorKind, Feature, Limit, Result, bail, corrupt,
            decode_err, unsupported,
        },
        geom::{Extent, Size},
        io::{
            Access, BoxFut, ProfileId,
            path::{child, strip_extension},
        },
        pixel::SampleLayout,
        source::{
            AssociatedDesc, BlobId, Container, ImageDesc, Layout, LevelSource, Metadata, Missing,
            Placed, Plane, SpatialIndex, Vendor,
        },
    },
    formats::{
        Driver, Hit, OpenCtx, Probe, SlideParts, background, bounds, mpp,
        properties::Properties,
        restart::{WholeFormat, broken, failed, sized_on_read},
    },
};

use super::{
    ini::{IniView, parse_ini},
    reader::{DataFile, ImageFormat, MTile, MiraxIndex, MiraxRegions, Stored, paint_order},
};

// The open charges its tables and its steps to the slide's `Limits::tile_table_bytes`, all
// levels together and before the memory is taken: a crafted `Index.dat` or `Slidedat.ini`
// fails the open with `LimitExceeded` instead of filling memory or running for hours.

/// A camera position: its place and its flag.
const POSITION_BYTES: u64 = (size_of::<(i64, i64)>() + size_of::<bool>()) as u64;

/// A step of the loops placing the tiles: the default 1 GiB allows 2^26 steps (a fixed bound
/// otherwise), so loops that place nothing still end.
const STEP_BYTES: u64 = 16;

/// A tile placed: 5 [`MTile`], for the level's list grown by doubling (2), the map of cells of
/// `paint_order`, its buckets a power of two (2), and the list kept (1).
const TILE_BYTES: u64 = 5 * size_of::<MTile>() as u64;

/// An item of a level: in the list made from the kept tiles (its exact size) and in the level's
/// `Arc<[Placed]>` it is copied to. The level's spatial index is charged apart, from what it
/// will hold ([`SpatialIndex::bytes_for`]).
const PLACED_BYTES: u64 = 2 * size_of::<Placed>() as u64;

/// Most bytes of `Slidedat.ini`.
const MAX_INI: u64 = 1 << 20;

/// Most bytes of `Index.dat`, read whole (the bound on a companion read whole).
const MAX_INDEX: u64 = 256 << 20;

/// 3DHISTECH MIRAX: a `.mrxs` file beside a directory of the same name holding `Slidedat.ini`,
/// `Index.dat` and the data files.
pub(crate) struct Mirax;

impl Driver for Mirax {
    fn container(&self) -> Container {
        Container::Mirax
    }

    fn name(&self) -> &'static str {
        "mrxs"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            let Some(dir) = data_dir(p.path()) else {
                return Ok(None);
            };
            if !p.exists(&child(&dir, "Slidedat.ini")?).await? {
                return Ok(None);
            }
            Ok(Some(Hit {
                profile: ProfileId::MRXS,
                state: Box::new(dir),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(async move {
            let dir = *hit
                .state
                .downcast::<String>()
                .map_err(|_| corrupt(CorruptKind::Other, "MRXS: a hit of another driver"))?;
            open(cx, &dir).await
        })
    }
}

/// The data directory of a `.mrxs` file at `path`, relative to the directory holding it: the
/// file's name without its extension. `None` for another extension.
fn data_dir(path: &str) -> Option<String> {
    let name = path.rsplit_once('/').map_or(path, |(_, n)| n);
    if !name.to_ascii_lowercase().ends_with(".mrxs") {
        return None;
    }
    let dir = strip_extension(name);
    (!dir.is_empty() && dir != name).then(|| dir.to_string())
}

/// A non-hierarchical layer of `Slidedat.ini`, and the number of its first record in
/// Index.dat (records are numbered across layers in INI order).
struct NonHier {
    /// `i` of the `NONHIER_{i}_...` keys.
    index: usize,
    name: String,
    values: Vec<String>,
    first_record: i64,
}

pub(super) fn i32_at(b: &[u8], off: usize) -> Result<i32> {
    off.checked_add(4)
        .and_then(|end| b.get(off..end))
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map(i32::from_le_bytes)
        .ok_or_else(|| corrupt(CorruptKind::Truncated, "MRXS: Index.dat truncated"))
}

/// A stored image from its Index.dat fields: `None` when one is negative or the file is not one
/// of the `file_count` data files.
fn stored(file: i32, offset: i32, len: i32, file_count: i64) -> Option<Stored> {
    let file = u32::try_from(file)
        .ok()
        .filter(|&f| i64::from(f) < file_count)?;
    Some(Stored {
        file,
        offset: u64::try_from(offset).ok()?,
        len: u64::try_from(len).ok()?,
    })
}

/// A position in Index.dat: never negative (read as a usize, -1 would wrap the sums after it).
fn ptr_at(b: &[u8], off: usize) -> Result<usize> {
    usize::try_from(i32_at(b, off)?)
        .map_err(|_| corrupt(CorruptKind::OutOfRange, "MRXS: negative Index.dat pointer"))
}

/// `a + b` for positions in Index.dat; past `usize` is past the end of the file.
fn add(a: usize, b: usize) -> Result<usize> {
    a.checked_add(b)
        .ok_or_else(|| corrupt(CorruptKind::Truncated, "MRXS: Index.dat truncated"))
}

/// `openslide.bounds-*` from the box around the level-0 tiles (left, top, right, bottom):
/// clipped to the level, none when it covers the whole level, all zero without tiles.
pub(super) fn set_bounds(
    props: &mut Properties,
    extent: Option<(i64, i64, i64, i64)>,
    lw: i64,
    lh: i64,
) {
    let (x0, y0, x1, y1) = extent.unwrap_or_default();
    let (x0, y0, x1, y1) = (x0.max(0), y0.max(0), x1.min(lw), y1.min(lh));
    if (x0, y0, x1, y1) == (0, 0, lw, lh) {
        return;
    }
    let (w, h) = ((x1 - x0).max(0), (y1 - y0).max(0));
    for (k, v) in [("x", x0), ("y", y0), ("width", w), ("height", h)] {
        props.insert(format!("openslide.bounds-{k}"), v.to_string());
    }
}

/// The whole companion file `rel`, at most `max` bytes.
async fn read_whole(cx: &OpenCtx<'_>, rel: &str, max: u64) -> Result<(BlobId, bytes::Bytes)> {
    let id = cx.open(rel).await?;
    let len = cx.blob(id)?.len();
    if len > max {
        bail!(OutOfRange, "{rel}: more than {max} bytes");
    }
    Ok((id, cx.read(id, 0..len).await?))
}

/// The data files of the slide, opened as they are first named.
struct Files<'a> {
    dir: &'a str,
    names: Vec<String>,
    ids: Vec<Option<BlobId>>,
}

impl Files<'_> {
    /// The blob of data file `n`, opened now if it was not.
    async fn get(&mut self, cx: &OpenCtx<'_>, n: u32) -> Result<BlobId> {
        let i = usize::try_from(n).unwrap_or(usize::MAX);
        let Some(name) = self.names.get(i) else {
            bail!(OutOfRange, "MRXS: data file {n}");
        };
        if let Some(id) = self.ids[i] {
            return Ok(id);
        }
        let id = cx.open(&child(self.dir, name)?).await?;
        self.ids[i] = Some(id);
        Ok(id)
    }

    /// Every data file `used` names that is not open yet, opened on its first read
    /// ([`OpenCtx::open_lazy`]): a data file is opened when it is first read, and
    /// an open on a store makes no request for the others. Local files are opened now; one that
    /// fails for a passing reason (an I/O error) is opened by its first read instead, one that
    /// does not open for a reason of its own (missing, damaged) is kept as failed: the reads of
    /// its images fail, the others' do not. Past `open_requests`, the open fails.
    async fn open_used(&mut self, cx: &OpenCtx<'_>, used: &[bool]) -> Result<Vec<DataFile>> {
        let mut out = Vec::with_capacity(self.names.len());
        for (i, name) in self.names.iter().enumerate() {
            if let Some(id) = self.ids[i] {
                out.push(DataFile::Open(id));
                continue;
            }
            if !used[i] {
                out.push(DataFile::Unused);
                continue;
            }
            match cx.open_lazy(&child(self.dir, name)?).await {
                Ok(id) => {
                    self.ids[i] = Some(id);
                    out.push(DataFile::Open(id));
                }
                Err(e @ Error::LimitExceeded { .. }) => return Err(e),
                Err(e) => out.push(DataFile::Failed {
                    name: name.clone(),
                    not_found: e.kind() == ErrorKind::NotFound,
                    why: e.to_string(),
                }),
            }
        }
        Ok(out)
    }
}

/// The bytes of a stored item of the slide (the position buffer).
async fn read_item(cx: &OpenCtx<'_>, files: &mut Files<'_>, s: Stored) -> Result<bytes::Bytes> {
    if s.len > cx.limits().tile_bytes.as_bytes() {
        bail!(OutOfRange, "MRXS: image of {} bytes", s.len);
    }
    let id = files.get(cx, s.file).await?;
    let len = cx.blob(id)?.len();
    let end = s
        .offset
        .checked_add(s.len)
        .filter(|&e| e <= len)
        .ok_or_else(|| {
            corrupt(
                CorruptKind::Truncated,
                format!(
                    "MRXS: {} bytes at {} past the end of its file",
                    s.len, s.offset
                ),
            )
        })?;
    cx.read(id, s.offset..end).await
}

/// A level as the open places it.
struct LevelParts {
    images: Vec<Stored>,
    /// Its pieces in paint order.
    tiles: Vec<MTile>,
    extent: Extent,
    tile_hint: Size,
    downsample: f64,
}

struct Params {
    concat: i64,
    image_w: u32,
    image_h: u32,
    overlap: (f64, f64),
    format: ImageFormat,
    fill: u32,
    mpp: (f64, f64),
}

/// The format an `IMAGE_FORMAT` (a level's images) or `*_IMAGE_TYPE` (an associated image)
/// value names; another one is Unsupported.
fn image_format(f: &str) -> Result<ImageFormat> {
    match f {
        "JPEG" => Ok(ImageFormat::Jpeg),
        "PNG" => Ok(ImageFormat::Png),
        "BMP24" => Ok(ImageFormat::Bmp),
        f => Err(unsupported(
            Container::Mirax,
            Feature::Compression(format!("image format {f}").into()),
        )),
    }
}

async fn open(cx: &OpenCtx<'_>, dir: &str) -> Result<SlideParts> {
    let (_, ini_text) = read_whole(cx, &child(dir, "Slidedat.ini")?, MAX_INI).await?;
    let ini = parse_ini(&String::from_utf8_lossy(&ini_text));
    let v = IniView(&ini);
    let slide_id = v.get("GENERAL", "SLIDE_ID")?.to_string();
    // camera images: a few hundred a side; divisions: 1 to 4
    let images_x: i64 = v.int_in("GENERAL", "IMAGENUMBER_X", 1..=1 << 20)?;
    let images_y: i64 = v.int_in("GENERAL", "IMAGENUMBER_Y", 1..=1 << 20)?;
    let div = v
        .opt("GENERAL", "CameraImageDivisionsPerSide")
        .map_or(Ok(1), |s| {
            s.parse::<i64>()
                .map_err(|_| corrupt(CorruptKind::Other, "MRXS: divisions"))
        })?;
    if !(1..=256).contains(&div) {
        bail!(OutOfRange, "MRXS: bad image grid");
    }
    if v.get("HIERARCHICAL", "HIER_0_NAME")? != "Slide zoom level" {
        bail!(Unrecognised, "MRXS: HIER_0 is not the slide zoom level");
    }
    let zoom_levels: i64 = v.int_in("HIERARCHICAL", "HIER_0_COUNT", 1..=32)?;
    let index_name = v.get("HIERARCHICAL", "INDEXFILE")?.to_string();
    let file_count: i64 = v.int_in("DATAFILE", "FILE_COUNT", 0..=1 << 16)?;
    let names: Vec<String> = (0..file_count)
        .map(|i| v.get("DATAFILE", &format!("FILE_{i}")).map(str::to_string))
        .collect::<Result<_>>()?;
    for n in &names {
        child(dir, n)?;
    }

    let mut params = Vec::new();
    let mut exp = 0;
    for k in 0..zoom_levels {
        let sec = v
            .get("HIERARCHICAL", &format!("HIER_0_VAL_{k}_SECTION"))?
            .to_string();
        let f = v.int(&sec, "IMAGE_CONCAT_FACTOR")?;
        exp = f.saturating_add(exp);
        if exp > 30 || f < 0 || (k > 0 && f == 0) {
            bail!(OutOfRange, "MRXS: bad IMAGE_CONCAT_FACTOR");
        }
        let format = image_format(v.get(&sec, "IMAGE_FORMAT")?)?;
        // the low 32 bits, as `as u32` keeps them
        let bgr = v.int(&sec, "IMAGE_FILL_COLOR_BGR")? as u32;
        let image_w: u32 = v.int_in(&sec, "DIGITIZER_WIDTH", 1..=1 << 16)?;
        let image_h: u32 = v.int_in(&sec, "DIGITIZER_HEIGHT", 1..=1 << 16)?;
        // at most an image, either way: the level sizes are sums of image sizes less overlaps
        let overlap = |k: &str, size: u32| -> Result<f64> {
            let o = v.float(&sec, k)?;
            if !(o.is_finite() && o.abs() <= f64::from(size)) {
                bail!(OutOfRange, "MRXS: [{sec}] {k} = {o}");
            }
            Ok(o)
        };
        params.push(Params {
            concat: 1 << exp,
            image_w,
            image_h,
            overlap: (
                overlap("OVERLAP_X", image_w)?,
                overlap("OVERLAP_Y", image_h)?,
            ),
            format,
            fill: (bgr & 0xff) << 16 | (bgr & 0xff00) | (bgr >> 16 & 0xff),
            mpp: (
                v.float(&sec, "MICROMETER_PER_PIXEL_X")?,
                v.float(&sec, "MICROMETER_PER_PIXEL_Y")?,
            ),
        });
    }

    // non-hierarchical records: numbered across layers in INI order
    let nonhier_count: i64 = v.int_in("HIERARCHICAL", "NONHIER_COUNT", 0..=1 << 12)?;
    let mut layers = Vec::new();
    for i in 0..nonhier_count {
        let name = v
            .get("HIERARCHICAL", &format!("NONHIER_{i}_NAME"))?
            .to_string();
        let count: i64 = v.int_in("HIERARCHICAL", &format!("NONHIER_{i}_COUNT"), 0..=1 << 16)?;
        layers.push((name, count));
    }
    // each value is a line of the file or empty: more values than the file has bytes is a
    // crafted count, refused before a string is made of each (at most 2^12 x 2^16 = 2^28)
    let values: i64 = layers.iter().map(|&(_, count)| count).sum();
    let ini_bytes = i64::try_from(ini_text.len()).unwrap_or(i64::MAX);
    if values > ini_bytes {
        bail!(
            OutOfRange,
            "MRXS: {values} non-hierarchical values in a Slidedat.ini of {ini_bytes} bytes"
        );
    }
    let mut nonhier = Vec::with_capacity(layers.len());
    let mut rec = 0;
    for (i, (name, count)) in layers.into_iter().enumerate() {
        let values = (0..count)
            .map(|j| {
                v.opt("HIERARCHICAL", &format!("NONHIER_{i}_VAL_{j}"))
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        nonhier.push(NonHier {
            index: i,
            name,
            values,
            first_record: rec,
        });
        rec += count;
    }
    let layer = |name: &str| nonhier.iter().find(|l: &&NonHier| l.name == name);
    let layer_record = |name: &str| layer(name).map(|l| l.first_record);
    let value_record = |name: &str, val: &str| {
        layer(name).and_then(|l| {
            l.values
                .iter()
                .position(|x| x == val)
                .and_then(|j| l.first_record.checked_add(i64::try_from(j).ok()?))
        })
    };

    let (_, index) = read_whole(cx, &child(dir, &index_name)?, MAX_INDEX).await?;
    let header_end = 5usize.saturating_add(slide_id.len());
    if index.get(..5) != Some(b"01.02") || index.get(5..header_end) != Some(slide_id.as_bytes()) {
        bail!(
            Unrecognised,
            "MRXS: Index.dat header does not match SLIDE_ID"
        );
    }
    let hier_root = header_end;
    let hier_ptr = ptr_at(&index, hier_root)?;
    let nonhier_ptr = ptr_at(&index, add(hier_root, 4)?)?;
    let nonhier_item = |r: i64| -> Result<Stored> {
        let at = usize::try_from(r)
            .ok()
            .and_then(|r| r.checked_mul(4)?.checked_add(nonhier_ptr))
            .ok_or_else(|| {
                corrupt(
                    CorruptKind::OutOfRange,
                    format!("MRXS: non-hierarchical record {r}"),
                )
            })?;
        let head = ptr_at(&index, at)?;
        if i32_at(&index, head)? != 0 {
            bail!(Unrecognised, "MRXS: bad non-hierarchical list");
        }
        let page = ptr_at(&index, add(head, 4)?)?;
        if i32_at(&index, page)? < 1 {
            bail!(Unrecognised, "MRXS: empty non-hierarchical page");
        }
        let it = add(page, 8)?;
        let (offset, size, file) = (
            i32_at(&index, add(it, 8)?)?,
            i32_at(&index, add(it, 12)?)?,
            i32_at(&index, add(it, 16)?)?,
        );
        stored(file, offset, size, file_count)
            .ok_or_else(|| corrupt(CorruptKind::OutOfRange, "MRXS: bad non-hierarchical item"))
    };

    // the data files are opened as they are first needed: the position buffer's now, the
    // others on their first read
    let mut files = Files {
        dir,
        ids: vec![None; names.len()],
        names,
    };
    let mut used = vec![false; files.names.len()];

    // camera positions, level-0 pixels
    let positions_x = images_x / div;
    let npos = positions_x.saturating_mul(images_y / div);
    let Some(npos) = usize::try_from(npos).ok().filter(|&n| n <= 1 << 24) else {
        bail!(OutOfRange, "MRXS: {npos} camera positions");
    };
    let p0 = &params[0];
    let pos_record = layer_record("VIMSLIDE_POSITION_BUFFER")
        .map(|r| (r, false))
        .or(layer_record("StitchingIntensityLayer").map(|r| (r, true)));
    let has_geometry = pos_record.is_some() || p0.overlap.0 != 0.0 || p0.overlap.1 != 0.0;
    // the open's tables and steps against the slide's budget, all levels together: the
    // positions first, then each step and each tile placed
    let max_table = cx.limits().tile_table_bytes.as_bytes();
    let mut table = npos as u64 * POSITION_BYTES;
    cx.limits().within(Limit::TileTableBytes, table)?;
    let mut pos0: Vec<(i64, i64)> = Vec::with_capacity(npos);
    // 9 bytes a position, at most 2^24 positions: within a u64 and a usize
    let pos_bytes = 9 * npos;
    if let Some((r, compressed)) = pos_record {
        let item = nonhier_item(r)?;
        // 9 bytes a position, inflated: a larger buffer is wrong whatever it holds
        if item.len > pos_bytes as u64 + (1 << 20) {
            bail!(
                OutOfRange,
                "MRXS: position buffer of {} bytes for {npos} positions",
                item.len
            );
        }
        let raw = read_item(cx, &mut files, item).await?;
        let buf = if compressed {
            let mut out = Vec::with_capacity(pos_bytes);
            flate2::read::ZlibDecoder::new(&raw[..])
                .take(pos_bytes as u64 + 1)
                .read_to_end(&mut out)
                .map_err(|e| decode_err(CodecName::Deflate, format!("MRXS positions: {e}")))?;
            out
        } else {
            raw.to_vec()
        };
        if buf.len() != pos_bytes {
            bail!(
                Inconsistent,
                "MRXS: position buffer of {} bytes for {npos} positions",
                buf.len()
            );
        }
        for &[flag, x0, x1, x2, x3, y0, y1, y2, y3] in buf.as_chunks::<9>().0 {
            if flag & 0xfe != 0 {
                bail!(Other, "MRXS: bad position flag");
            }
            let x = i64::from(i32::from_le_bytes([x0, x1, x2, x3]));
            let y = i64::from(i32::from_le_bytes([y0, y1, y2, y3]));
            pos0.push((x * p0.concat, y * p0.concat));
        }
    } else {
        for i in 0..npos as i64 {
            pos0.push((
                ((i % positions_x) as f64 * (f64::from(p0.image_w) * div as f64 - p0.overlap.0))
                    as i64,
                ((i / positions_x) as f64 * (f64::from(p0.image_h) * div as f64 - p0.overlap.1))
                    as i64,
            ));
        }
    }

    let mut active = vec![false; npos];
    // nominal level size: photo overlaps removed at each photo boundary
    let base = |n: i64, size: u32, overlap: f64| {
        let mut b: i64 = 0;
        for i in 0..n {
            if i % div != div - 1 || i == n - 1 {
                b += i64::from(size);
            } else {
                b = (b as f64 + (f64::from(size) - overlap)) as i64;
            }
        }
        b
    };
    let base_w = base(images_x, p0.image_w, p0.overlap.0);
    let base_h = base(images_y, p0.image_h, p0.overlap.1);
    if base_w < 1 || base_h < 1 {
        bail!(OutOfRange, "MRXS: level of {base_w}x{base_h}");
    }
    let mut levels: Vec<LevelParts> = Vec::new();
    // records are 16 bytes of Index.dat; levels whose slots name one page place its records at
    // each, so all levels together hold at most what the file does
    let most_records = index.len() / 16;
    let mut records = 0usize;
    for (k, p) in params.iter().enumerate() {
        let ppi = (p.concat / div).max(1);
        let (divisor, tiles_per_image, positions_per_tile) = if has_geometry {
            (p.concat.min(div), ppi, 1)
        } else {
            (p.concat, 1, ppi)
        };
        let tile_w = f64::from(p.image_w) / tiles_per_image as f64;
        let tile_h = f64::from(p.image_h) / tiles_per_image as f64;
        // records of this level
        let slot = ptr_at(&index, add(hier_ptr, 4 * k)?)?;
        if i32_at(&index, slot)? != 0 {
            bail!(Unrecognised, "MRXS: bad level list");
        }
        let mut page = ptr_at(&index, add(slot, 4)?)?;
        // the level's records in file order: (x, y) of the camera image, the stored image
        let mut recs: Vec<(i64, i64, Stored)> = Vec::new();
        loop {
            let count = i32_at(&index, page)?;
            let next = i32_at(&index, add(page, 4)?)?;
            let Ok(count) = usize::try_from(count) else {
                bail!(Other, "MRXS: bad page");
            };
            for r in 0..count {
                records += 1;
                if records > most_records {
                    bail!(
                        OutOfRange,
                        "MRXS: more records than Index.dat holds ({most_records})"
                    );
                }
                let at = add(add(page, 8)?, r.saturating_mul(16))?;
                let (idx, offset, len, file) = (
                    i32_at(&index, at)?,
                    i32_at(&index, add(at, 4)?)?,
                    i32_at(&index, add(at, 8)?)?,
                    i32_at(&index, add(at, 12)?)?,
                );
                let Some(item) = stored(file, offset, len, file_count).filter(|_| idx >= 0) else {
                    bail!(Other, "MRXS: bad record");
                };
                let (x, y) = (i64::from(idx) % images_x, i64::from(idx) / images_x);
                if y >= images_y || x % p.concat != 0 || y % p.concat != 0 {
                    bail!(OutOfRange, "MRXS: bad image index {idx}");
                }
                recs.push((x, y, item));
            }
            if next == 0 {
                break;
            }
            // pages follow each other in the file
            page = add(add(page, 8)?, count.saturating_mul(16))?;
        }
        // a later record of an image replaces the earlier ones (its tiles are the same cells,
        // and `paint_order` keeps the last): only the last is placed, so copies of a record
        // place nothing more
        let mut last: HashMap<(i64, i64), usize> = HashMap::with_capacity(recs.len());
        for (i, &(x, y, _)) in recs.iter().enumerate() {
            last.insert((x, y), i);
        }
        let mut images = Vec::new();
        let mut tiles = Vec::new();
        for (i, &(x, y, item)) in recs.iter().enumerate() {
            if last.get(&(x, y)) != Some(&i) {
                continue;
            }
            // records are 16 bytes of an Index.dat of at most 256 MiB: fewer than 2^24
            let image = u32::try_from(images.len()).unwrap_or(u32::MAX);
            images.push(item);
            for yi in 0..tiles_per_image {
                let yy = y + yi * div;
                if yy >= images_y {
                    break;
                }
                for xi in 0..tiles_per_image {
                    let xx = x + xi * div;
                    if xx >= images_x {
                        break;
                    }
                    table += STEP_BYTES;
                    if table > max_table {
                        cx.limits().within(Limit::TileTableBytes, table)?;
                    }
                    let (xp, yp) = (xx / div, yy / div);
                    // images past the last whole photo of a row have no position: the index
                    // below would give them the first one of the next row
                    if xp >= positions_x {
                        continue;
                    }
                    let cp = usize::try_from(yp * positions_x + xp).unwrap_or(usize::MAX);
                    let Some(&(px, py)) = pos0.get(cp) else {
                        continue;
                    };
                    if k == 0 {
                        if px == 0 && py == 0 && (xp != 0 || yp != 0) {
                            continue;
                        }
                        if let Some(a) = active.get_mut(cp) {
                            *a = true;
                        }
                    } else {
                        let mut any = false;
                        'scan: for ypp in yp..(yp + positions_per_tile).min(images_y / div) {
                            for xpp in xp..(xp + positions_per_tile).min(positions_x) {
                                table += STEP_BYTES;
                                if table > max_table {
                                    cx.limits().within(Limit::TileTableBytes, table)?;
                                }
                                let at =
                                    usize::try_from(ypp * positions_x + xpp).unwrap_or(usize::MAX);
                                if active.get(at).copied().unwrap_or(false) {
                                    any = true;
                                    break 'scan;
                                }
                            }
                        }
                        if !any {
                            continue;
                        }
                    }
                    let x0 = px + i64::from(p0.image_w) * (xx - xp * div);
                    let y0 = py + i64::from(p0.image_h) * (yy - yp * div);
                    let sx = (tile_w * xi as f64).round() as u32;
                    let sy = (tile_h * yi as f64).round() as u32;
                    let ex = (tile_w * (xi + 1) as f64).round() as u32;
                    let ey = (tile_h * (yi + 1) as f64).round() as u32;
                    table += TILE_BYTES;
                    if table > max_table {
                        cx.limits().within(Limit::TileTableBytes, table)?;
                    }
                    tiles.push(MTile {
                        col: x / divisor + xi,
                        row: y / divisor + yi,
                        image,
                        sx,
                        sy,
                        sw: ex - sx,
                        sh: ey - sy,
                        x: (x0 as f64 / p.concat as f64).round() as i64,
                        y: (y0 as f64 / p.concat as f64).round() as i64,
                    });
                }
            }
        }
        let keep = paint_order(&tiles);
        for t in &keep {
            if let Some(s) = images.get(t.image as usize) {
                used[s.file as usize] = true;
            }
        }
        let ds = (p.concat / params[0].concat) as f64;
        levels.push(LevelParts {
            images,
            tiles: keep,
            // both at least 1 (`base_w`, `base_h`) before the division
            extent: Extent {
                w: u64::try_from(base_w / p.concat).unwrap_or(0),
                h: u64::try_from(base_h / p.concat).unwrap_or(0),
            },
            tile_hint: Size {
                w: tile_w.round() as u32,
                h: tile_h.round() as u32,
            },
            downsample: ds,
        });
    }

    let mut props = Properties::new();
    props.insert("openslide.vendor".into(), "mirax".into());
    for (g, kv) in &ini {
        for (k, val) in kv {
            props.insert(format!("mirax.{g}.{k}"), val.clone());
        }
    }
    // NaN, infinite, zero or negative: no pixel size
    for (k, v) in [("openslide.mpp-x", p0.mpp.0), ("openslide.mpp-y", p0.mpp.1)] {
        if v.is_finite() && v > 0.0 {
            props.insert(k.into(), format!("{v}"));
        }
    }
    props.insert(
        "openslide.background-color".into(),
        format!("{:06X}", p0.fill),
    );
    // the box around the tiles level 0 paints (replaced ones left out)
    let extent = levels[0].tiles.iter().fold(None, |e, t| {
        let (l, t, r, b) = (t.x, t.y, t.x + i64::from(t.sw), t.y + i64::from(t.sh));
        Some(match e {
            Some((l0, t0, r0, b0)) => (l.min(l0), t.min(t0), r.max(r0), b.max(b0)),
            None => (l, t, r, b),
        })
    });
    let l0 = levels[0].extent;
    set_bounds(
        &mut props,
        extent,
        i64::try_from(l0.w).unwrap_or(i64::MAX),
        i64::try_from(l0.h).unwrap_or(i64::MAX),
    );
    if let Some(o) = v
        .opt("GENERAL", "OBJECTIVE_MAGNIFICATION")
        .and_then(|s| s.trim_end_matches('x').parse::<i64>().ok())
        .filter(|&o| o > 0)
    {
        props.insert("openslide.objective-power".into(), o.to_string());
    }
    // the section of a value of a non-hierarchical layer
    let value_section = |name: &str, val: &str| {
        layer(name).and_then(|l| {
            let j = l.values.iter().position(|x| x == val)?;
            v.opt(
                "HIERARCHICAL",
                &format!("NONHIER_{}_VAL_{j}_SECTION", l.index),
            )
        })
    };
    let mut assoc_items = Vec::new();
    for (name, val, type_key) in [
        (
            "macro",
            "ScanDataLayer_SlideThumbnail",
            "THUMBNAIL_IMAGE_TYPE",
        ),
        ("label", "ScanDataLayer_SlideBarcode", "BARCODE_IMAGE_TYPE"),
        (
            "thumbnail",
            "ScanDataLayer_SlidePreview",
            "PREVIEW_IMAGE_TYPE",
        ),
    ] {
        let Some(r) = value_record("Scan data layer", val) else {
            continue;
        };
        let Ok(item) = nonhier_item(r) else {
            continue;
        };
        // decoded as the codec its type names, as the levels' images; JPEG when the type is
        // not given (the only one seen). A type lamelle does not decode fails its reads alone
        let format = value_section("Scan data layer", val)
            .and_then(|sec| v.opt(sec, type_key))
            .map_or(Ok(ImageFormat::Jpeg), image_format);
        let format = match format {
            Ok(ImageFormat::Jpeg) => WholeFormat::Jpeg,
            Ok(ImageFormat::Png) => WholeFormat::Png,
            Ok(ImageFormat::Bmp) => WholeFormat::Bmp,
            Err(e) => {
                assoc_items.push((name, Err(e), item));
                continue;
            }
        };
        used[item.file as usize] = true;
        assoc_items.push((name, Ok(format), item));
    }

    let blobs: Arc<[DataFile]> = files.open_used(cx, &used).await?.into();
    let mut out_levels = Vec::with_capacity(levels.len());
    for (l, p) in levels.into_iter().zip(&params) {
        let LevelParts {
            images,
            tiles: keep,
            extent,
            tile_hint,
            downsample: ds,
        } = l;
        let regions = MiraxRegions::new(&keep);
        // the items, their copy and their spatial index, charged before each is made: a tile
        // of a crafted slide sits in up to 64 of the index's buckets
        table = table.saturating_add((keep.len() as u64).saturating_mul(PLACED_BYTES));
        cx.limits().within(Limit::TileTableBytes, table)?;
        let items: Vec<Placed> = keep.iter().map(MTile::placed).collect();
        table = table.saturating_add(SpatialIndex::bytes_for(&items));
        cx.limits().within(Limit::TileTableBytes, table)?;
        let items: Arc<[Placed]> = items.into();
        let spatial = SpatialIndex::new(Arc::clone(&items));
        out_levels.push(LevelSource {
            extent,
            downsample: ds,
            tile_hint,
            layout: Layout::Placed {
                items,
                spatial,
                index: Arc::new(MiraxIndex {
                    images,
                    files: Arc::clone(&blobs),
                    size: Size {
                        w: p.image_w,
                        h: p.image_h,
                    },
                }),
            },
            codecs: SmallVec::from_buf([p.format.codec()]),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: Some(Arc::new(regions)),
        });
    }

    // sized by their first read, not here: the open reads none of their data files
    let mut associated: Vec<AssociatedDesc> = Vec::new();
    for (name, format, item) in assoc_items {
        let format = match format {
            Ok(f) => f,
            Err(e) => {
                associated.push(failed(name, e));
                continue;
            }
        };
        let end = item.offset.saturating_add(item.len);
        match blobs.get(item.file as usize) {
            Some(DataFile::Open(blob)) => {
                associated.push(sized_on_read(
                    name,
                    format,
                    *blob,
                    item.offset..end,
                    cx.limits().tile_bytes.as_bytes(),
                ));
            }
            // its file did not open: listed, and its error when read
            Some(f) => associated.push(broken(name, &f.error())),
            None => {}
        }
    }

    let bg = background(&props);
    let meta = Metadata {
        container: Container::Mirax,
        vendor: Some(Vendor::ThreeDHistech),
        flavor: "mirax",
        mpp: mpp(&props),
        objective_power: props
            .get("openslide.objective-power")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0),
        bounds: bounds(&props),
        background: bg,
    };
    let properties: BTreeMap<String, String> = props;
    Ok(SlideParts {
        meta,
        properties,
        images: vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: bg,
            levels: out_levels,
        }],
        associated,
        icc: None,
    })
}
