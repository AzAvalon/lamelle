//! One array: its grid of chunks, the files that hold them and their codec, from its `zarr.json`.

use serde_json::Value;

use crate::core::{
    error::{Feature, Result, bail, unsupported},
    geom::Size,
    source::{Codec, Container},
};

use super::{
    codecs::{Chain, Dims, chain, codecs_of, configuration, unsupported_codec},
    files::MAX_FILES,
    json::{name_of, shape, shown, sizes},
    names::CodecNames,
};

/// The most chunks of a shard, whose index has 16 bytes for each: 1,024 x 1,024.
const MAX_ENTRIES: u64 = 1 << 20;

/// The shortest side of a file, in pixels, in a level of more than [`SMALL_LEVEL`] files. Each file is
/// a request: with these two bounds a read of `w` x `h` pixels opens
/// `3 * (w / 64 + 2) * (h / 64 + 2)` files at most, or [`SMALL_LEVEL`].
const MIN_FILE_SIDE: u64 = 64;
const SMALL_LEVEL: u64 = 1024;

/// The longest side of an image or a chunk, as `check_levels` has it of a level.
const MAX_SIDE: u64 = crate::formats::MAX_LEVEL_SIDE;

/// The fields of the metadata of an array, all that the specification has.
const FIELDS: [&str; 11] = [
    "zarr_format",
    "node_type",
    "shape",
    "data_type",
    "chunk_grid",
    "chunk_key_encoding",
    "fill_value",
    "codecs",
    "attributes",
    "storage_transformers",
    "dimension_names",
];

/// The index of the shards of an array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ShardIndex {
    /// Chunks in a shard.
    pub entries: u64,
    /// It is at the start of a shard, not at its end.
    pub at_start: bool,
    /// A CRC-32C follows it.
    pub has_checksum: bool,
}

impl ShardIndex {
    /// Bytes of its entries: the offset and the length of each chunk.
    pub fn entry_bytes(&self) -> u64 {
        // at most MAX_ENTRIES
        self.entries * 16
    }

    /// Bytes it takes in a shard.
    pub fn stored_bytes(&self) -> u64 {
        self.entry_bytes() + if self.has_checksum { 4 } else { 0 }
    }
}

/// One value for each of the rows, the columns and the colours of an array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Yxc {
    pub y: u64,
    pub x: u64,
    pub c: u64,
}

impl Yxc {
    fn new(dims: Dims, of: impl Fn(usize) -> u64) -> Yxc {
        Yxc {
            y: of(dims.y),
            x: of(dims.x),
            c: of(dims.c),
        }
    }

    fn each(self, other: Yxc, f: impl Fn(u64, u64) -> u64) -> Yxc {
        Yxc {
            y: f(self.y, other.y),
            x: f(self.x, other.x),
            c: f(self.c, other.c),
        }
    }

    fn product(self) -> u64 {
        self.y.saturating_mul(self.x).saturating_mul(self.c)
    }

    /// The steps between neighbours along each dimension, in a block of this size whose places are
    /// numbered in the order of the dimensions `at`, the last one fastest.
    fn steps(self, at: Dims) -> Yxc {
        let sizes = [(at.y, self.y), (at.x, self.x), (at.c, self.c)];
        Yxc::new(at, |d| {
            sizes
                .iter()
                .filter(|(other, _)| *other > d)
                .fold(1, |step, (_, n)| step.saturating_mul(*n))
        })
    }

    /// The number of this place in a block of these `steps`.
    fn number(self, steps: Yxc) -> u64 {
        self.y * steps.y + self.x * steps.x + self.c * steps.c
    }
}

/// How the files of an array are named.
#[derive(Clone, Debug)]
pub(super) struct Keys {
    /// The directory of the array, with a slash at its end when it is not the top.
    pub prefix: String,
    /// The keys start with `c` (`default`), or not (`v2`).
    is_default: bool,
    separator: char,
    /// How many dimensions the array has, and which are the rows, the columns and the colours. The
    /// others are of one chunk.
    dims: usize,
    at: Dims,
    /// The files along each dimension, and the steps between their numbers.
    grid: Yxc,
    steps: Yxc,
}

impl Keys {
    /// The path of file `n` of the array.
    pub fn path(&self, n: u64) -> String {
        let of = self.place(n);
        let mut path = self.prefix.clone();
        if self.is_default {
            path.push('c');
        }
        for d in 0..self.dims {
            if d > 0 || self.is_default {
                path.push(self.separator);
            }
            let i = match d {
                d if d == self.at.y => of.y,
                d if d == self.at.x => of.x,
                d if d == self.at.c => of.c,
                _ => 0,
            };
            path.push_str(&i.to_string());
        }
        path
    }

    /// The place of file `n`; the files are numbered in the order of the dimensions.
    fn place(&self, n: u64) -> Yxc {
        self.steps
            .each(self.grid, |step, size| n / step.max(1) % size.max(1))
    }
}

/// What the metadata of an array says of its chunks.
pub(super) struct Array {
    pub width: u64,
    pub height: u64,
    /// The pixels of a chunk: those of a shard are its smallest chunks.
    pub tile: Size,
    /// The colours of a stored chunk, 3 or 1.
    pub colors: u32,
    /// Chunks in a file, along each dimension.
    pub in_file: Yxc,
    /// Files.
    pub files: Yxc,
    /// The steps between the numbers of the chunks of a file, as the index of a shard has them: in
    /// the order of the dimensions.
    steps: Yxc,
    pub index: Option<ShardIndex>,
    pub keys: Keys,
    pub codec: Codec,
    /// The length of a stored chunk, when it is known.
    pub stored: Option<u64>,
    pub fill: u8,
}

impl Array {
    /// The array of `meta`, its `zarr.json`, which is in the directory `prefix`.
    ///
    /// # Errors
    ///
    /// It is not an array of 8-bit RGB, or its layout or its codecs are not supported.
    pub fn new(
        meta: &Value,
        at: Dims,
        dims: usize,
        prefix: &str,
        names: &CodecNames,
    ) -> Result<Array> {
        if meta.get("node_type").and_then(Value::as_str) != Some("array") {
            bail!(Inconsistent, "Zarr: {prefix:?} is not an array");
        }
        check_format(meta, &FIELDS)?;
        let ty = name_of(
            meta.get("data_type").unwrap_or(&Value::Null),
            "the data type",
        )?;
        if ty != "uint8" {
            return Err(unsupported(
                Container::Zarr,
                Feature::Samples(format!("samples of type {}", shown(ty)).into()),
            ));
        }
        if let Some(Value::Array(all)) = meta.get("storage_transformers")
            && !all.is_empty()
        {
            return Err(unsupported(
                Container::Zarr,
                Feature::Layout("storage transformers".into()),
            ));
        }
        let shape = shape(meta)?;
        if shape.len() != dims {
            bail!(
                Inconsistent,
                "Zarr: an array of {} dimensions, for an image of {dims}",
                shape.len()
            );
        }
        let of = |all: &[u64], d: usize| all.get(d).copied().unwrap_or(0);
        let size = Yxc::new(at, |d| of(&shape, d));
        let others = |all: &[u64]| {
            (0..dims)
                .filter(|&d| d != at.y && d != at.x && d != at.c)
                .all(|d| of(all, d) == 1)
        };
        if size.c != 3 || !others(&shape) {
            let detail = format!(
                "arrays of {shape:?}: an image of 3 colours, one depth and one time is read"
            );
            return Err(unsupported(
                Container::Zarr,
                Feature::Samples(detail.into()),
            ));
        }
        let sides = 1..=MAX_SIDE;
        if !sides.contains(&size.y) || !sides.contains(&size.x) {
            bail!(
                OutOfRange,
                "Zarr: an image of {} x {} pixels",
                size.x,
                size.y
            );
        }

        let file = grid(meta.get("chunk_grid").unwrap_or(&Value::Null), dims)?;
        let codecs = meta.get("codecs").unwrap_or(&Value::Null);
        let shard = shard(codecs, dims)?;
        let chunk = shard.as_ref().map_or(&file, |s| &s.chunk);
        if !others(&file) || !others(chunk) {
            return Err(unsupported(
                Container::Zarr,
                Feature::Layout("chunks of several depths or times".into()),
            ));
        }
        let (file, chunk) = (
            Yxc::new(at, |d| of(&file, d)),
            Yxc::new(at, |d| of(chunk, d)),
        );
        for side in [file.y, file.x, chunk.y, chunk.x] {
            if !sides.contains(&side) {
                bail!(OutOfRange, "Zarr: chunks of {side} pixels on a side");
            }
        }
        if !matches!(chunk.c, 1 | 3) || !matches!(file.c, 1 | 3) {
            return Err(unsupported(
                Container::Zarr,
                Feature::Layout(format!("chunks of {} colours", chunk.c.max(file.c)).into()),
            ));
        }
        let rest = file.each(chunk, |file, chunk| file % chunk);
        if rest != (Yxc { y: 0, x: 0, c: 0 }) {
            bail!(Inconsistent, "Zarr: shards that are not whole chunks");
        }
        let in_file = file.each(chunk, |file, chunk| file / chunk);
        let files = size.each(file, u64::div_ceil);
        if files.product() > MAX_FILES {
            bail!(
                OutOfRange,
                "Zarr: an array of {} files, more than {MAX_FILES}",
                files.product()
            );
        }
        let is_short = |file: u64, level: u64| file < MIN_FILE_SIDE.min(level);
        if files.product() > SMALL_LEVEL && (is_short(file.x, size.x) || is_short(file.y, size.y)) {
            let detail = format!(
                "a level in {} files of {} x {} pixels: past {SMALL_LEVEL} files, their sides must be \
                 of {MIN_FILE_SIDE} pixels at least (larger chunks, or shards)",
                files.product(),
                file.x,
                file.y
            );
            return Err(unsupported(Container::Zarr, Feature::Layout(detail.into())));
        }
        let index = match &shard {
            Some(shard) => Some(shard.index(in_file.product())?),
            None => None,
        };

        let chunk_codecs = shard.as_ref().map_or(codecs, |s| s.codecs);
        let chain: Chain = chain(chunk_codecs, dims, names)?;
        // 1 or 3
        let colors = if chunk.c == 1 { 1 } else { 3 };
        let samples = chain.samples(at, colors)?;
        let fill = fill_value(meta)?;
        // within 1..=2^31
        let tile = Size {
            w: u32::try_from(chunk.x).unwrap_or(u32::MAX),
            h: u32::try_from(chunk.y).unwrap_or(u32::MAX),
        };
        Ok(Array {
            width: size.x,
            height: size.y,
            tile,
            colors,
            in_file,
            files,
            steps: in_file.steps(at),
            index,
            keys: keys(meta, prefix, dims, at, files)?,
            codec: chain.codec(samples, fill),
            stored: chain.plain_bytes(tile.pixels(), colors),
            fill,
        })
    }

    /// The file and the number in it of the chunk of colour `c` at row `y` and column `x`.
    pub fn place(&self, y: u64, x: u64, c: u64) -> (u64, u64) {
        let at = Yxc { y, x, c };
        let file = at.each(self.in_file, |at, n| at / n);
        let inner = at.each(self.in_file, |at, n| at % n);
        (file.number(self.keys.steps), inner.number(self.steps))
    }
}

/// Fails for a node of another version of Zarr than 3, and for one with a field that is not one of
/// `known`: the specification has a reader refuse it, unless it is an object that says
/// `"must_understand": false`.
pub(super) fn check_format(meta: &Value, known: &[&str]) -> Result<()> {
    match meta.get("zarr_format").and_then(Value::as_u64) {
        Some(3) => {}
        Some(v) => {
            return Err(unsupported(
                Container::Zarr,
                Feature::Other(format!("version {v} of Zarr: only version 3 is read").into()),
            ));
        }
        None => bail!(Unrecognised, "Zarr: a zarr.json that states no version"),
    }
    let may_ignore = |v: &Value| v.get("must_understand") == Some(&Value::Bool(false));
    let unknown = meta
        .as_object()
        .into_iter()
        .flatten()
        .find(|(name, v)| !known.contains(&name.as_str()) && !may_ignore(v));
    match unknown {
        None => Ok(()),
        Some((name, _)) => Err(unsupported(
            Container::Zarr,
            Feature::Other(format!("the field {} of a zarr.json", shown(name)).into()),
        )),
    }
}

/// The shape of the chunks of a regular grid.
fn grid(grid: &Value, dims: usize) -> Result<Vec<u64>> {
    let name = name_of(grid, "the grid of chunks")?;
    if name != "regular" {
        return Err(unsupported(
            Container::Zarr,
            Feature::Layout(format!("a chunk grid of type {}", shown(name)).into()),
        ));
    }
    sizes(
        configuration(grid).get("chunk_shape"),
        dims,
        "the shape of a chunk",
    )
}

/// The `sharding_indexed` codec of an array.
struct Shard<'v> {
    chunk: Vec<u64>,
    codecs: &'v Value,
    has_checksum: bool,
    at_start: bool,
}

/// The shards of an array, `None` when it has none.
fn shard(codecs: &Value, dims: usize) -> Result<Option<Shard<'_>>> {
    let all = codecs_of(codecs, "codecs")?;
    let mut found = None;
    for codec in all {
        if name_of(codec, "a codec")? == "sharding_indexed" {
            found = Some(codec);
        }
    }
    let Some(codec) = found else {
        return Ok(None);
    };
    if all.len() > 1 {
        return Err(unsupported(
            Container::Zarr,
            Feature::Layout("shards behind another codec".into()),
        ));
    }
    let c = configuration(codec);
    let at_start = match c.get("index_location").and_then(Value::as_str) {
        None | Some("end") => false,
        Some("start") => true,
        Some(other) => bail!(
            Unrecognised,
            "Zarr: the index of the shards at {}",
            shown(other)
        ),
    };
    let mut has_checksum = false;
    let index = codecs_of(
        c.get("index_codecs").unwrap_or(&Value::Null),
        "index_codecs",
    )?;
    for (i, codec) in index.iter().enumerate() {
        match (i, name_of(codec, "an index codec")?) {
            (0, "bytes") => {
                let endian = configuration(codec).get("endian").and_then(Value::as_str);
                if endian != Some("little") {
                    return Err(unsupported(
                        Container::Zarr,
                        Feature::Layout("a shard index that is not little-endian".into()),
                    ));
                }
            }
            (1, "crc32c") => has_checksum = true,
            (_, name) => return Err(unsupported_codec(name)),
        }
    }
    if index.is_empty() {
        bail!(Inconsistent, "Zarr: a shard index without codecs");
    }
    Ok(Some(Shard {
        chunk: sizes(
            c.get("chunk_shape"),
            dims,
            "the shape of a chunk of a shard",
        )?,
        codecs: c.get("codecs").unwrap_or(&Value::Null),
        has_checksum,
        at_start,
    }))
}

impl Shard<'_> {
    fn index(&self, entries: u64) -> Result<ShardIndex> {
        if entries > MAX_ENTRIES {
            bail!(
                OutOfRange,
                "Zarr: shards of {entries} chunks, more than {MAX_ENTRIES}"
            );
        }
        Ok(ShardIndex {
            entries,
            at_start: self.at_start,
            has_checksum: self.has_checksum,
        })
    }
}

/// The value of the samples of a chunk that is not stored.
fn fill_value(meta: &Value) -> Result<u8> {
    let fill = meta.get("fill_value");
    match fill.and_then(Value::as_u64).map(u8::try_from) {
        Some(Ok(v)) => Ok(v),
        _ => bail!(Inconsistent, "Zarr: a fill value that is not of 0 to 255"),
    }
}

/// How the files of the array are named (`chunk_key_encoding`).
fn keys(meta: &Value, prefix: &str, dims: usize, at: Dims, files: Yxc) -> Result<Keys> {
    let encoding = meta.get("chunk_key_encoding").unwrap_or(&Value::Null);
    let name = name_of(encoding, "chunk_key_encoding")?;
    let is_default = match name {
        "default" => true,
        "v2" => false,
        _ => {
            return Err(unsupported(
                Container::Zarr,
                Feature::Layout(format!("chunk keys of type {}", shown(name)).into()),
            ));
        }
    };
    let separator = match configuration(encoding).get("separator") {
        None if is_default => '/',
        None => '.',
        Some(Value::String(s)) if s == "/" => '/',
        Some(Value::String(s)) if s == "." => '.',
        Some(_) => bail!(
            Unrecognised,
            "Zarr: chunk keys separated by neither / nor ."
        ),
    };
    Ok(Keys {
        prefix: prefix.to_string(),
        is_default,
        separator,
        dims,
        at,
        grid: files,
        steps: files.steps(at),
    })
}
