//! Opening an OME-Zarr image: the group's metadata, then that of its arrays, at once. The files
//! of the chunks are left to the reads.

use std::sync::Arc;

use futures_util::future::join_all;
use serde_json::Value;
use smallvec::smallvec;

use crate::{
    core::{
        cursor::{to_usize, wide},
        error::{Error, ErrorKind, Feature, Result, bail, unsupported},
        geom::{Extent, Grid, Point},
        io::{Access, Blob, ProfileId, read},
        source::{Container, Layout, LevelSource, Missing},
    },
    formats::{
        Format, FormatInfo, OpenCtx, Paths, Probe, SlideParts,
        dicom::{DICOM_HEAD, is_dicom},
        mean_downsample,
        properties::{Nested, Properties, fmt_f64},
        registry::fails_the_open,
    },
};

use super::{
    files::{FileSet, Files, MAX_FILES},
    index::LevelIndex,
    json::{check_len, parse},
    level::{Array, check_format},
    ome::{Described, Image, described},
};

/// The metadata of a node of Zarr v3.
const META: &str = "zarr.json";

/// The metadata of Zarr v2, which is not read.
const V2: [&str; 3] = [".zgroup", ".zattrs", ".zarray"];

/// The fields of the metadata of a group: those of the specification, and the copy of the metadata
/// below it that zarr-python writes.
const GROUP_FIELDS: [&str; 4] = [
    "zarr_format",
    "node_type",
    "attributes",
    "consolidated_metadata",
];

/// Files beside a `zarr.json` looked at together.
const LOOKED_AT_ONCE: usize = 32;

/// How deep the attributes shown as properties are nested at most.
const MAX_DEPTH: usize = 4;

/// OME-Zarr: a directory with a `zarr.json`, opened by its path or by that of its `zarr.json`.
pub(crate) struct Zarr;

impl Format for Zarr {
    const INFO: FormatInfo = FormatInfo {
        name: "ome-zarr",
        container: Container::Zarr,
        vendor: None,
        flavor: "ome-zarr",
        profile: ProfileId::ZARR,
        paths: Paths::Named(META),
        samples: &[(
            "zarr",
            "s.zarr",
            &[
                "s.zarr/zarr.json",
                "s.zarr/0/zarr.json",
                "s.zarr/0/c/0/0/0",
                "s.zarr/1/zarr.json",
                "s.zarr/1/c/0/0/0",
                "s.zarr/2/zarr.json",
                "s.zarr/2/c/0/0/0",
            ],
        )],
    };
    /// The directory of the image, relative to the one that holds the path opened: with a slash
    /// at its end, or empty.
    type Found = String;

    async fn probe(p: &Probe<'_>) -> Result<Option<String>> {
        let name = p.path().rsplit('/').next().unwrap_or(p.path());
        if p.main().is_some() {
            if V2.contains(&name) {
                return Err(version_2());
            }
            if name != META {
                return Ok(None);
            }
            p.keep_main();
            return Ok(Some(String::new()));
        }
        if !p.is_dir() {
            return Ok(None);
        }
        let dir = if name.is_empty() {
            String::new()
        } else {
            format!("{name}/")
        };
        let document = format!("{dir}{META}");
        if p.is_found(&document) {
            return Ok(Some(dir));
        }
        let entries = match p.list(name).await {
            Ok(entries) => entries,
            // more files than a listing reads: too many for a series
            Err(e) if e.fell_short() => return Ok(p.exists(&document).await?.then_some(dir)),
            Err(e) if fails_the_open(&e) => return Err(e),
            // the driver of DICOM says why
            Err(_) => return Ok(None),
        };
        let (of_zarr, others): (Vec<&str>, Vec<&str>) = entries
            .iter()
            .filter(|e| !e.is_dir)
            .filter_map(|e| e.path.rsplit('/').next())
            .partition(|name| *name == META || V2.contains(name));
        if of_zarr.is_empty() || holds_dicom(p, &dir, others).await? {
            return Ok(None);
        }
        if of_zarr.contains(&META) {
            Ok(Some(dir))
        } else {
            Err(version_2())
        }
    }

    async fn open(cx: &OpenCtx<'_>, dir: String) -> Result<SlideParts> {
        let mut dir = dir;
        let mut group = document(cx, &dir).await?;
        let mut described = image_of(&group)?;
        if matches!(described, Described::Series) {
            dir.push_str("0/");
            group = document(cx, &dir).await?;
            described = image_of(&group)?;
        }
        let Described::Image(image) = described else {
            bail!(Inconsistent, "Zarr: series in a series");
        };
        let attributes = group.get("attributes").unwrap_or(&Value::Null);
        let mut properties = properties(cx, &image, attributes)?;
        // the attributes may be long: not kept while the arrays are read
        drop(group);

        let arrays = arrays(cx, &dir, &image).await?;
        let fill = arrays.first().map_or(0, |a| a.fill);
        if arrays.iter().any(|a| a.fill != fill) {
            return Err(unsupported(
                Container::Zarr,
                Feature::Samples("levels of different fill values".into()),
            ));
        }
        properties.insert(
            "openslide.background-color".into(),
            format!("{fill:02X}{fill:02X}{fill:02X}"),
        );
        Ok(SlideParts {
            properties,
            levels: levels(cx, arrays)?,
            associated: Vec::new(),
            icc: None,
        })
    }
}

/// Whether one of the files `names` of the directory `dir` is of DICOM: a series is opened by its
/// directory, whatever else is there. The chunks of an array, thousands of them when the array itself
/// is opened, are told by their names and not looked at. A file called `.dcm` is looked at first, alone, and stays
/// open: finding a series takes no request that its open would not make.
async fn holds_dicom(p: &Probe<'_>, dir: &str, mut names: Vec<&str>) -> Result<bool> {
    names.retain(|name| !is_chunk_key(name));
    names.sort_by_key(|name| !name.to_ascii_lowercase().ends_with(".dcm"));
    let (first, rest) = names.split_at(names.len().min(1));
    for some in std::iter::once(first).chain(rest.chunks(LOOKED_AT_ONCE)) {
        for looked in join_all(
            some.iter()
                .map(|name| is_of_dicom(p, format!("{dir}{name}"))),
        )
        .await
        {
            if looked? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether `name` is that of a chunk whose key has no directories: `0.12.3`, `c.0.12.3`, of two to five
/// dimensions, the most of OME-Zarr. The names DICOM files have from their UIDs are of more numbers.
fn is_chunk_key(name: &str) -> bool {
    let key = name.strip_prefix("c.").unwrap_or(name);
    let is_number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    (2..=5).contains(&key.split('.').count()) && key.split('.').all(is_number)
}

/// Whether the file `rel` is of DICOM; one that cannot be read is not, as for the driver of DICOM.
async fn is_of_dicom(p: &Probe<'_>, rel: String) -> Result<bool> {
    match p.sniff(&rel, DICOM_HEAD, is_dicom).await {
        Err(e) if fails_the_open(&e) => Err(e),
        looked => Ok(looked.unwrap_or(false)),
    }
}

fn version_2() -> Error {
    unsupported(
        Container::Zarr,
        Feature::Other("version 2 of Zarr: only version 3 is read".into()),
    )
}

/// What the group `meta` describes.
fn image_of(meta: &Value) -> Result<Described> {
    let node = meta.get("node_type").and_then(Value::as_str);
    if node == Some("group") {
        check_format(meta, &GROUP_FIELDS)?;
    }
    match node {
        Some("group") => described(meta.get("attributes").unwrap_or(&Value::Null)),
        Some("array") => Err(unsupported(
            Container::Zarr,
            Feature::Layout("an array on its own: open the group of an OME-Zarr image".into()),
        )),
        _ => bail!(Unrecognised, "Zarr: a node that is neither group nor array"),
    }
}

/// The `zarr.json` of the directory `dir`.
async fn document(cx: &OpenCtx<'_>, dir: &str) -> Result<Value> {
    let path = format!("{dir}{META}");
    let text = text(cx, &path).await?;
    parse(&text, &path)
}

/// The bytes of the document `path`, closed once read: a slide has as many as levels, and reads
/// none after its open.
async fn text(cx: &OpenCtx<'_>, path: &str) -> Result<bytes::Bytes> {
    let (file, head) = cx.sniff(path, 64 << 10).await?;
    let file = file.view();
    let len = file.len();
    check_len(len, cx.limits().tag_bytes.as_bytes())?;
    if len <= wide(head.len()) {
        return Ok(head);
    }
    read(file.as_ref(), 0..len, Access::Metadata).await
}

/// The arrays of the levels of `image`, in its order: largest first.
async fn arrays(cx: &OpenCtx<'_>, dir: &str, image: &Image) -> Result<Vec<Array>> {
    let prefixes: Vec<String> = image
        .levels
        .iter()
        .map(|path| match path.as_str() {
            "" => dir.to_string(),
            path => format!("{dir}{path}/"),
        })
        .collect();
    let paths: Vec<String> = prefixes.iter().map(|p| format!("{p}{META}")).collect();
    let texts = join_all(paths.iter().map(|path| text(cx, path))).await;
    let mut arrays: Vec<Array> = Vec::with_capacity(paths.len());
    for ((prefix, path), text) in prefixes.iter().zip(&paths).zip(texts) {
        let text = match text {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                bail!(Inconsistent, "Zarr: a level without its array, {path:?}")
            }
            text => text?,
        };
        // one at a time: parsed, a document is several times its length
        let array = Array::new(
            &parse(&text, path)?,
            image.at,
            image.dims,
            &cx.beside(prefix)?,
            &cx.options().zarr_codecs,
        )?;
        if let Some(before) = arrays.last()
            && (array.width > before.width || array.height > before.height)
        {
            bail!(
                Inconsistent,
                "Zarr: a level of {} x {} after one of {} x {}",
                array.width,
                array.height,
                before.width,
                before.height
            );
        }
        arrays.push(array);
    }
    Ok(arrays)
}

/// The levels of `arrays`, over one blob of all their files.
fn levels(cx: &OpenCtx<'_>, arrays: Vec<Array>) -> Result<Vec<LevelSource>> {
    let mut sets = Vec::with_capacity(arrays.len());
    let mut count = 0u64;
    let mut firsts = Vec::with_capacity(arrays.len());
    for array in &arrays {
        firsts.push(count);
        sets.push(FileSet {
            first: count,
            keys: array.keys.clone(),
            index: array.index,
        });
        // MAX_FILES an array at most, and 64 arrays
        count += array.files.y * array.files.x * array.files.c;
    }
    if count > MAX_FILES {
        bail!(
            OutOfRange,
            "Zarr: an image of {count} files, more than {MAX_FILES}"
        );
    }
    // what is remembered of each file
    cx.charge_table(count * 4)?;
    let blob = cx.make(|dir, is_local| -> Arc<dyn Blob> {
        Arc::new(Files::new(dir, is_local, sets, count, ProfileId::ZARR))
    })?;
    let base = arrays.first().map_or((1, 1), |a| (a.width, a.height));
    let most = cx.limits().tile_bytes.as_bytes();
    let mut levels = Vec::with_capacity(arrays.len());
    for (array, first) in arrays.into_iter().zip(firsts) {
        let extent = Extent {
            w: array.width,
            h: array.height,
        };
        let grid = Grid {
            extent,
            tile: array.tile,
            origin: Point::default(),
            clipped_edge: false,
        };
        // the pixels of a chunk fit the address space
        to_usize(array.tile.pixels().saturating_mul(3))?;
        levels.push(LevelSource {
            extent,
            downsample: mean_downsample(base, (array.width, array.height)),
            tile_hint: array.tile,
            codecs: smallvec![array.codec.clone()],
            layout: Layout::Grid {
                grid,
                index: Arc::new(LevelIndex {
                    blob,
                    first,
                    cols: grid.cols(),
                    array,
                    most,
                }),
            },
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        });
    }
    Ok(levels)
}

/// The pixel size, the name and the version of the image, and the attributes the group has beside
/// `ome` (`zarr.<name>`): texts, numbers and booleans, those in objects by their path.
fn properties(cx: &OpenCtx<'_>, image: &Image, attributes: &Value) -> Result<Properties> {
    let mut nested = Nested::new(cx.limits());
    for (name, value) in [("name", &image.name), ("version", &image.version)] {
        if let Some(value) = value {
            nested.insert("ome", name, value)?;
        }
    }
    if let Value::Object(all) = attributes {
        for (name, value) in all.iter().filter(|(name, _)| *name != "ome") {
            attribute(&mut nested, "zarr", name, value, MAX_DEPTH)?;
        }
    }
    let mut p = nested.into_properties();
    if let Some((x, y)) = image.mpp {
        p.insert("openslide.mpp-x".into(), fmt_f64(x));
        p.insert("openslide.mpp-y".into(), fmt_f64(y));
    }
    Ok(p)
}

fn attribute(
    to: &mut Nested<'_>,
    prefix: &str,
    name: &str,
    value: &Value,
    depth: usize,
) -> Result<()> {
    match value {
        Value::String(s) => to.insert(prefix, name, s),
        Value::Number(n) => to.insert(prefix, name, &n.to_string()),
        Value::Bool(b) => to.insert(prefix, name, &b.to_string()),
        Value::Object(all) if depth > 1 => {
            let prefix = format!("{prefix}.{name}");
            all.iter()
                .try_for_each(|(name, value)| attribute(to, &prefix, name, value, depth - 1))
        }
        Value::Object(_) | Value::Array(_) | Value::Null => Ok(()),
    }
}
