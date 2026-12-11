//! Recording a golden file from a reader, replaying the requests of a recorded file on another
//! reader, and comparing two recordings.
//!
//! A reader is anything that implements [`Source`]: this crate in its own tests. A recording is a JSON tree ([`Value`]) in the layout of the
//! golden files; [`compare`] walks two of them and lists every difference.

use std::path::Path;

use super::{
    json::{self, Value},
    requests::{self, DZ_SETS, DzSet, LevelGeom, Read},
};

/// The `recorded_at` of every corpus file.
pub const RECORDED_AT: &str = "initial";

/// What a call failed with: the error's kind (the name of its variant) and its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub kind: String,
    pub message: String,
}

/// The result of one call of a [`Source`].
pub type Outcome<T> = Result<T, Failure>;

/// Decoded RGB pixels, rows packed top to bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// A slide as the recorder reads it.
pub trait Source {
    /// The format's stable name (`"aperio"`, `"generic-tiff"`...).
    fn format(&self) -> String;
    /// Levels from the finest to the coarsest.
    fn levels(&self) -> Vec<LevelGeom>;
    /// Every property, sorted by name.
    fn properties(&self) -> Vec<(String, String)>;
    /// Names of the associated images, in the reader's order.
    fn associated(&self) -> Vec<String>;
    fn read_associated(&self, name: &str) -> Outcome<Pixels>;
    /// The ICC profile; `None` when the slide has none.
    fn icc(&self) -> Outcome<Option<Vec<u8>>>;
    /// The rectangles of `level` holding data: x, y, width, height.
    fn data_regions(&self, level: usize) -> Outcome<Vec<(i64, i64, u64, u64)>>;
    /// The pixels of `r`, RGB (3 bytes per pixel) or RGBA (4).
    fn read(&self, r: &Read, rgba: bool) -> Outcome<Vec<u8>>;
    /// The Deep Zoom pyramid of `set`; `None` when the reader has no Deep Zoom.
    fn deepzoom(&self, set: &DzSet) -> Option<Outcome<Box<dyn DzSource + '_>>>;
}

/// A Deep Zoom pyramid as the recorder reads it.
pub trait DzSource {
    /// Per Deep Zoom level, from the smallest: width, height, columns, rows.
    fn levels(&self) -> Vec<[u64; 4]>;
    /// The native region tile (`col`, `row`) of `level` reads (or covers, for a composed level):
    /// native level, x, y, width, height, then the tile's width and height.
    fn tile_region(&self, level: usize, col: u64, row: u64) -> Outcome<[i64; 7]>;
    /// The tile's pixels in the set's pixel format (RGB).
    fn tile(&self, level: usize, col: u64, row: u64) -> Outcome<Vec<u8>>;
}

/// The decoders a recording was made with, and the CPU features the build targets. Pixel hashes
/// depend on both, so a file is compared only by a reader of the same build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Build {
    /// `"rust"` (lamelle-jpeg) or `"turbojpeg"`.
    pub jpeg: String,
    /// `"rust"` (j2k) or `"openjpeg"`.
    pub j2k: String,
    pub target_cpu: String,
    pub arch: String,
}

impl Build {
    /// This build, with the given decoders.
    pub fn this(jpeg: &str, j2k: &str) -> Build {
        Build {
            jpeg: jpeg.into(),
            j2k: j2k.into(),
            target_cpu: target_cpu().into(),
            arch: std::env::consts::ARCH.into(),
        }
    }

    /// The directory of this back-end set in a corpus: `pure-rust` for the Rust decoders, else
    /// the two decoders' names (`turbojpeg-openjpeg`).
    pub fn set_name(&self) -> String {
        if self.jpeg == "rust" && self.j2k == "rust" {
            "pure-rust".into()
        } else {
            format!("{}-{}", self.jpeg, self.j2k)
        }
    }

    fn to_value(&self) -> Value {
        Value::object([
            ("jpeg", Value::str(&self.jpeg)),
            ("j2k", Value::str(&self.j2k)),
            ("target_cpu", Value::str(&self.target_cpu)),
            ("arch", Value::str(&self.arch)),
        ])
    }
}

/// The CPU level the code was compiled for, from the target features enabled at build time:
/// `x86-64`, `x86-64-v2`, `-v3` or `-v4`; `aarch64`, or `aarch64-graviton2` with the features
/// of Graviton 2 and later.
pub fn target_cpu() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        if cfg!(all(
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "avx512cd",
            target_feature = "avx512dq",
            target_feature = "avx512vl"
        )) {
            "x86-64-v4"
        } else if cfg!(all(
            target_feature = "avx2",
            target_feature = "bmi2",
            target_feature = "fma",
            target_feature = "movbe"
        )) {
            "x86-64-v3"
        } else if cfg!(all(target_feature = "sse4.2", target_feature = "popcnt")) {
            "x86-64-v2"
        } else {
            "x86-64"
        }
    } else if cfg!(target_arch = "aarch64") {
        if cfg!(all(
            target_feature = "lse",
            target_feature = "rdm",
            target_feature = "dotprod",
            target_feature = "fp16"
        )) {
            "aarch64-graviton2"
        } else {
            "aarch64"
        }
    } else {
        std::env::consts::ARCH
    }
}

/// What identifies a recording.
#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    /// `synthetic/<name>` for a synthetic slide, else its name in `bench/slides.toml`.
    pub slide: String,
    /// The commit the corpus was recorded at.
    pub commit: String,
    pub build: Build,
    /// The seed of the random requests.
    pub seed: u64,
    /// The level-0 point the parity regions are placed around; the slide's centre when `None`.
    pub centre: Option<(f64, f64)>,
}

/// `blake3:` and the first 16 bytes of the BLAKE3 hash of `bytes`, in hexadecimal: enough to
/// tell two images apart, short enough to keep corpus files small.
pub fn hash(bytes: &[u8]) -> String {
    hex(&blake3::hash(bytes))
}

fn hex(h: &blake3::Hash) -> String {
    let mut s = String::with_capacity(7 + 32);
    s.push_str("blake3:");
    for b in &h.as_bytes()[..16] {
        s.push(char::from(HEX[usize::from(b >> 4)]));
        s.push(char::from(HEX[usize::from(b & 15)]));
    }
    s
}

/// A [`hash`] of bytes given piece by piece (a file read in pieces, not whole): the same text
/// as [`hash`] of the pieces joined.
#[derive(Default)]
pub struct StreamHash(blake3::Hasher);

impl StreamHash {
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// Adds the bytes of `r` to its end, in pieces of 64 KiB.
    pub fn update_reader(&mut self, mut r: impl std::io::Read) -> std::io::Result<()> {
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            self.0.update(&buf[..n]);
        }
    }

    pub fn finish(&self) -> String {
        hex(&self.0.finalize())
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Deep Zoom tiles: level, column, row.
type Tiles = Vec<(usize, u64, u64)>;

/// The requests of a recording.
struct Plan {
    reads: Vec<Read>,
    /// Per Deep Zoom set, the tiles to read; `None`: chosen from the pyramid.
    dz: Vec<(DzSet, Option<Tiles>)>,
}

/// Records `src`: metadata, the requests generated from its geometry and the header's seed,
/// and the Deep Zoom tiles of every set of [`DZ_SETS`].
pub fn record(src: &dyn Source, h: &Header) -> Value {
    let levels = src.levels();
    let plan = Plan {
        reads: requests::reads(&levels, h.centre, h.seed),
        dz: DZ_SETS.iter().map(|s| (*s, None)).collect(),
    };
    run(src, h, &levels, &plan)
}

/// The recording of a slide that failed to open.
pub fn open_failed(h: &Header, f: &Failure) -> Value {
    let mut m = header_members(h);
    m.push(("open_error".into(), failure(f)));
    Value::Object(m)
}

/// Records `src` with the requests of `expected` (a recording of the same slide), as `build`:
/// the recording [`compare`] checks against `expected`.
pub fn replay(src: &dyn Source, expected: &Value, build: &Build) -> Result<Value, String> {
    let h = Header {
        slide: field_str(expected, "slide")?.into(),
        commit: field_str(expected, "commit")?.into(),
        build: build.clone(),
        seed: expected
            .get("seed")
            .and_then(Value::as_u64)
            .ok_or("no seed")?,
        centre: match expected.get("centre") {
            None | Some(Value::Null) => None,
            Some(c) => {
                let c = c.as_array().ok_or("centre: not an array")?;
                match c {
                    [x, y] => Some((
                        x.as_f64().ok_or("centre: not a number")?,
                        y.as_f64().ok_or("centre: not a number")?,
                    )),
                    _ => return Err("centre: not two numbers".into()),
                }
            }
        },
    };
    let mut reads = Vec::new();
    for r in expected
        .get("reads")
        .and_then(Value::as_array)
        .unwrap_or(&[])
    {
        reads.push(request(r)?);
    }
    let mut dz = Vec::new();
    for s in expected
        .get("deepzoom")
        .and_then(Value::as_array)
        .unwrap_or(&[])
    {
        let name = field_str(s, "set")?;
        let set = *DZ_SETS
            .iter()
            .find(|d| d.name == name)
            .ok_or(format!("unknown Deep Zoom set {name}"))?;
        let mut tiles = Vec::new();
        for t in s.get("tiles").and_then(Value::as_array).unwrap_or(&[]) {
            let n = |k: &str| {
                t.get(k)
                    .and_then(Value::as_u64)
                    .ok_or(format!("tile: no {k}"))
            };
            tiles.push((
                usize::try_from(n("level")?).map_err(|e| e.to_string())?,
                n("col")?,
                n("row")?,
            ));
        }
        dz.push((set, Some(tiles)));
    }
    let levels = src.levels();
    Ok(run(src, &h, &levels, &Plan { reads, dz }))
}

/// The request of one recorded read.
pub(super) fn request(r: &Value) -> Result<Read, String> {
    let n = |k: &str| {
        r.get(k)
            .and_then(Value::as_i64)
            .ok_or(format!("read: no {k}"))
    };
    Ok(Read {
        level: usize::try_from(n("level")?).map_err(|e| e.to_string())?,
        x: n("x")?,
        y: n("y")?,
        w: u32::try_from(n("w")?).map_err(|e| e.to_string())?,
        h: u32::try_from(n("h")?).map_err(|e| e.to_string())?,
    })
}

fn field_str<'a>(v: &'a Value, k: &str) -> Result<&'a str, String> {
    v.get(k).and_then(Value::as_str).ok_or(format!("no {k}"))
}

fn header_members(h: &Header) -> Vec<(String, Value)> {
    let centre = match h.centre {
        Some((x, y)) => Value::Array(vec![float(x), float(y)]),
        None => Value::Null,
    };
    vec![
        ("slide".into(), Value::str(&h.slide)),
        ("recorded_at".into(), Value::str(RECORDED_AT)),
        ("commit".into(), Value::str(&h.commit)),
        ("build".into(), h.build.to_value()),
        ("seed".into(), Value::int(h.seed)),
        ("centre".into(), centre),
    ]
}

/// A float as JSON; NaN and infinities as text, which no other float equals.
fn float(v: f64) -> Value {
    Value::float(v).unwrap_or_else(|| Value::str(format!("{v}")))
}

fn failure(f: &Failure) -> Value {
    Value::object([
        ("error", Value::str(&f.kind)),
        ("message", Value::str(&f.message)),
    ])
}

fn outcome(o: Outcome<Value>) -> Value {
    o.unwrap_or_else(|f| failure(&f))
}

fn int(v: usize) -> Value {
    Value::int(u64::try_from(v).unwrap_or(u64::MAX))
}

fn run(src: &dyn Source, h: &Header, levels: &[LevelGeom], plan: &Plan) -> Value {
    let mut m = header_members(h);
    m.push(("format".into(), Value::str(src.format())));
    let levels_v = levels
        .iter()
        .map(|l| {
            Value::object([
                ("width", Value::int(l.width)),
                ("height", Value::int(l.height)),
                ("downsample", float(l.downsample)),
                (
                    "tile",
                    Value::Array(vec![Value::int(l.tile_width), Value::int(l.tile_height)]),
                ),
            ])
        })
        .collect();
    m.push(("levels".into(), Value::Array(levels_v)));
    // properties: each name and value, length-prefixed so that no two maps hash alike
    let props = src.properties();
    let mut bytes = Vec::new();
    for (k, v) in &props {
        for s in [k, v] {
            bytes.extend_from_slice(&u64::try_from(s.len()).unwrap_or(u64::MAX).to_le_bytes());
            bytes.extend_from_slice(s.as_bytes());
        }
    }
    m.push(("properties".into(), Value::str(hash(&bytes))));
    m.push((
        "properties_keys".into(),
        Value::Array(props.iter().map(|(k, _)| Value::str(k)).collect()),
    ));
    let assoc = src
        .associated()
        .into_iter()
        .map(|name| {
            let mut a = vec![("name".to_string(), Value::str(&name))];
            match src.read_associated(&name) {
                Ok(p) => {
                    a.push((
                        "size".into(),
                        Value::Array(vec![Value::int(p.width), Value::int(p.height)]),
                    ));
                    a.push(("rgb".into(), Value::str(hash(&p.data))));
                }
                Err(f) => a.push(("rgb".into(), failure(&f))),
            }
            Value::Object(a)
        })
        .collect();
    m.push(("associated".into(), Value::Array(assoc)));
    m.push((
        "icc".into(),
        outcome(
            src.icc()
                .map(|p| p.map_or(Value::Null, |b| Value::str(hash(&b)))),
        ),
    ));
    let regions = (0..levels.len())
        .map(|level| {
            let r = src.data_regions(level).map(|rs| {
                let mut b = u64::try_from(rs.len())
                    .unwrap_or(u64::MAX)
                    .to_le_bytes()
                    .to_vec();
                for (x, y, w, h) in rs {
                    b.extend_from_slice(&x.to_le_bytes());
                    b.extend_from_slice(&y.to_le_bytes());
                    b.extend_from_slice(&w.to_le_bytes());
                    b.extend_from_slice(&h.to_le_bytes());
                }
                Value::str(hash(&b))
            });
            Value::object([("level", int(level)), ("hash", outcome(r))])
        })
        .collect();
    m.push(("data_regions".into(), Value::Array(regions)));
    let reads = plan
        .reads
        .iter()
        .map(|r| {
            let px = |rgba| outcome(src.read(r, rgba).map(|b| Value::str(hash(&b))));
            Value::object([
                ("level", int(r.level)),
                ("x", Value::int(r.x)),
                ("y", Value::int(r.y)),
                ("w", Value::int(r.w)),
                ("h", Value::int(r.h)),
                ("rgb", px(false)),
                ("rgba", px(true)),
            ])
        })
        .collect();
    m.push(("reads".into(), Value::Array(reads)));
    let mut sets = Vec::new();
    for (set, tiles) in &plan.dz {
        let Some(dz) = src.deepzoom(set) else {
            continue;
        };
        let mut s = vec![("set".to_string(), Value::str(set.name))];
        match dz {
            Err(f) => s.push(("error".into(), failure(&f))),
            Ok(dz) => {
                let grid = dz.levels();
                s.push((
                    "levels".into(),
                    Value::Array(
                        grid.iter()
                            .map(|l| Value::Array(l.iter().map(|&v| Value::int(v)).collect()))
                            .collect(),
                    ),
                ));
                let picked = tiles.clone().unwrap_or_else(|| {
                    let g: Vec<(u64, u64)> = grid.iter().map(|l| (l[2], l[3])).collect();
                    requests::dz_tiles(&g, h.seed)
                });
                let tiles = picked
                    .iter()
                    .map(|&(z, col, row)| {
                        let region = dz
                            .tile_region(z, col, row)
                            .map(|r| Value::Array(r.iter().map(|&v| Value::int(v)).collect()));
                        let px = dz.tile(z, col, row).map(|b| Value::str(hash(&b)));
                        Value::object([
                            ("level", int(z)),
                            ("col", Value::int(col)),
                            ("row", Value::int(row)),
                            ("region", outcome(region)),
                            ("rgb", outcome(px)),
                        ])
                    })
                    .collect();
                s.push(("tiles".into(), Value::Array(tiles)));
            }
        }
        sets.push(Value::Object(s));
    }
    if !sets.is_empty() {
        m.push(("deepzoom".into(), Value::Array(sets)));
    }
    Value::Object(m)
}

/// One difference between two recordings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mismatch {
    /// Where: a path such as `reads[12] (level 0, 512 x 512 at 1024, 2048).rgb`.
    pub at: String,
    pub expected: String,
    pub actual: String,
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: expected {}, got {}",
            self.at, self.expected, self.actual
        )
    }
}

/// Every difference between `expected` and `actual`, two recordings of one slide.
///
/// The commit and `recorded_at` are not compared. A recording of another build is refused:
/// the only mismatch is then `build`. Two failures are equal whatever their kinds and messages,
/// since a reader may have other error types; a failure against a success is a mismatch.
/// A reader without Deep Zoom records no `deepzoom` entry, which shows as one mismatch at
/// `deepzoom` that such a reader's check may set aside.
pub fn compare(expected: &Value, actual: &Value) -> Vec<Mismatch> {
    let mut out = Vec::new();
    if expected.get("build") != actual.get("build") {
        out.push(mismatch(
            "build".into(),
            expected.get("build"),
            actual.get("build"),
        ));
        return out;
    }
    let (Value::Object(e), Value::Object(a)) = (expected, actual) else {
        out.push(mismatch(String::new(), Some(expected), Some(actual)));
        return out;
    };
    for (k, ev) in e {
        if k == "commit" || k == "recorded_at" {
            continue;
        }
        let av = a.iter().find(|(x, _)| x == k).map(|(_, v)| v);
        match av {
            Some(av) => walk(k.clone(), ev, av, &mut out),
            None => out.push(mismatch(k.clone(), Some(ev), None)),
        }
    }
    for (k, av) in a {
        if !e.iter().any(|(x, _)| x == k) {
            out.push(mismatch(k.clone(), None, Some(av)));
        }
    }
    out
}

fn mismatch(at: String, e: Option<&Value>, a: Option<&Value>) -> Mismatch {
    let text = |v: Option<&Value>| v.map_or("nothing".into(), compact);
    Mismatch {
        at,
        expected: text(e),
        actual: text(a),
    }
}

fn compact(v: &Value) -> String {
    json::write(v)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_failure(v: &Value) -> bool {
    v.get("error").is_some() && v.get("message").is_some()
}

/// A readable name for an array element: the request it records.
fn label(v: &Value) -> String {
    let n = |k: &str| v.get(k).map(compact);
    if let (Some(l), Some(x), Some(y), Some(w), Some(h)) =
        (n("level"), n("x"), n("y"), n("w"), n("h"))
    {
        return format!(" (level {l}, {w} x {h} at {x}, {y})");
    }
    match (n("level"), n("col"), n("row")) {
        (Some(l), Some(c), Some(r)) => format!(" (level {l}, tile {c}, {r})"),
        _ => match (v.get("set"), v.get("name")) {
            (Some(s), _) | (None, Some(s)) => format!(" ({})", compact(s)),
            _ => String::new(),
        },
    }
}

fn walk(at: String, e: &Value, a: &Value, out: &mut Vec<Mismatch>) {
    if is_failure(e) && is_failure(a) {
        return;
    }
    match (e, a) {
        (Value::Object(em), Value::Object(am)) if !is_failure(e) && !is_failure(a) => {
            for (k, ev) in em {
                match am.iter().find(|(x, _)| x == k) {
                    Some((_, av)) => walk(format!("{at}.{k}"), ev, av, out),
                    None => out.push(mismatch(format!("{at}.{k}"), Some(ev), None)),
                }
            }
            for (k, av) in am {
                if !em.iter().any(|(x, _)| x == k) {
                    out.push(mismatch(format!("{at}.{k}"), None, Some(av)));
                }
            }
        }
        (Value::Array(ea), Value::Array(aa)) => {
            if ea.len() != aa.len() {
                out.push(Mismatch {
                    at: format!("{at} (length)"),
                    expected: ea.len().to_string(),
                    actual: aa.len().to_string(),
                });
            }
            for (i, (ev, av)) in ea.iter().zip(aa).enumerate() {
                walk(format!("{at}[{i}]{}", label(ev)), ev, av, out);
            }
        }
        _ if e == a => {}
        _ => out.push(mismatch(at, Some(e), Some(a))),
    }
}

/// Reads and parses a golden file, refusing one larger than [`json::MAX_BYTES`] before reading
/// it.
pub fn read_file(path: &Path) -> Result<Value, String> {
    let len = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .len();
    if len > u64::try_from(json::MAX_BYTES).unwrap_or(u64::MAX) {
        return Err(format!(
            "{}: {len} bytes, more than {}",
            path.display(),
            json::MAX_BYTES
        ));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    json::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Writes a recording as a golden file.
pub fn write_file(path: &Path, v: &Value) -> std::io::Result<()> {
    std::fs::write(path, json::write(v))
}

#[cfg(test)]
pub(crate) mod tests {
    use rstest::rstest;

    use super::{
        Build, DzSource, Failure, Header, LevelGeom, Outcome, Pixels, Read, Source, compare, hash,
        json, open_failed, record, replay,
    };
    use crate::golden::requests::DzSet;

    /// A 300 x 200 slide of 64 px tiles and its half, pixel (x, y) = (x, y, level), plus a
    /// label, no ICC profile, and a Deep Zoom of two levels; `bump` changes one pixel value,
    /// `tweak` one thing that is not a pixel of a read.
    pub(crate) struct Fake {
        pub(crate) bump: u8,
        pub(crate) dz: bool,
        pub(crate) tweak: Tweak,
    }

    /// One difference of a [`Fake`] from the plain one.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Tweak {
        None,
        /// Another value for a property.
        Property,
        /// One property more.
        ExtraProperty,
        /// No associated image.
        NoAssociated,
        /// Another pixel in the associated image.
        AssociatedPixel,
        /// Level 1 one pixel wider.
        Geometry,
        /// Another downsample for level 1.
        Downsample,
        /// An ICC profile, where the plain slide has none.
        Icc,
        /// Another ICC profile than [`Tweak::Icc`].
        OtherIcc,
        /// Another rectangle of data.
        DataRegions,
        /// Another format name.
        Format,
    }

    impl Fake {
        fn px(&self, level: usize, x: i64, y: i64) -> Option<[u8; 3]> {
            let (w, h) = [(300, 200), (150, 100)][level];
            ((0..w).contains(&x) && (0..h).contains(&y)).then(|| {
                let v = [x as u8, y as u8, level as u8];
                if (x, y) == (10, 10) {
                    [v[0].wrapping_add(self.bump), v[1], v[2]]
                } else {
                    v
                }
            })
        }
    }

    struct FakeDz;

    impl DzSource for FakeDz {
        fn levels(&self) -> Vec<[u64; 4]> {
            vec![[1, 1, 1, 1], [300, 200, 2, 1]]
        }

        fn tile_region(&self, level: usize, col: u64, _row: u64) -> Outcome<[i64; 7]> {
            Ok([1 - level as i64, col as i64 * 254, 0, 254, 200, 254, 200])
        }

        fn tile(&self, level: usize, col: u64, row: u64) -> Outcome<Vec<u8>> {
            if level == 0 {
                Err(Failure {
                    kind: "Corrupt".into(),
                    message: "no".into(),
                })
            } else {
                Ok(vec![u8::try_from(col + row).unwrap(); 12])
            }
        }
    }

    impl Source for Fake {
        fn format(&self) -> String {
            if self.tweak == Tweak::Format {
                "aperio".into()
            } else {
                "generic-tiff".into()
            }
        }

        fn levels(&self) -> Vec<LevelGeom> {
            let (w1, d1) = match self.tweak {
                Tweak::Geometry => (151, 2.0),
                Tweak::Downsample => (150, 2.5),
                _ => (150, 2.0),
            };
            [(300, 200, 1.0), (w1, 100, d1)]
                .map(|(width, height, downsample)| LevelGeom {
                    width,
                    height,
                    downsample,
                    tile_width: 64,
                    tile_height: 64,
                })
                .to_vec()
        }

        fn properties(&self) -> Vec<(String, String)> {
            let vendor = if self.tweak == Tweak::Property {
                "other"
            } else {
                "generic-tiff"
            };
            let mut p = vec![("openslide.vendor".to_string(), vendor.to_string())];
            if self.tweak == Tweak::ExtraProperty {
                p.push(("tiff.Software".into(), "x".into()));
            }
            p
        }

        fn associated(&self) -> Vec<String> {
            if self.tweak == Tweak::NoAssociated {
                vec![]
            } else {
                vec!["label".into()]
            }
        }

        fn read_associated(&self, _name: &str) -> Outcome<Pixels> {
            let mut data = vec![1; 6];
            if self.tweak == Tweak::AssociatedPixel {
                data[4] = 2;
            }
            Ok(Pixels {
                width: 2,
                height: 1,
                data,
            })
        }

        fn icc(&self) -> Outcome<Option<Vec<u8>>> {
            Ok(match self.tweak {
                Tweak::Icc => Some(vec![1, 2, 3]),
                Tweak::OtherIcc => Some(vec![1, 2, 4]),
                _ => None,
            })
        }

        fn data_regions(&self, level: usize) -> Outcome<Vec<(i64, i64, u64, u64)>> {
            let x = i64::from(self.tweak == Tweak::DataRegions);
            Ok(vec![(x, 0, 300 >> level, 200 >> level)])
        }

        fn read(&self, r: &Read, rgba: bool) -> Outcome<Vec<u8>> {
            if r.w > 1500 {
                return Err(Failure {
                    kind: "RegionTooLarge".into(),
                    message: format!("{} wide", r.w),
                });
            }
            let mut out = Vec::new();
            for y in 0..i64::from(r.h) {
                for x in 0..i64::from(r.w) {
                    match (self.px(r.level, r.x + x, r.y + y), rgba) {
                        (Some(p), false) => out.extend_from_slice(&p),
                        (Some(p), true) => out.extend_from_slice(&[p[0], p[1], p[2], 255]),
                        (None, false) => out.extend_from_slice(&[255; 3]),
                        (None, true) => out.extend_from_slice(&[0; 4]),
                    }
                }
            }
            Ok(out)
        }

        fn deepzoom(&self, _set: &DzSet) -> Option<Outcome<Box<dyn DzSource + '_>>> {
            self.dz.then(|| Ok(Box::new(FakeDz) as Box<dyn DzSource>))
        }
    }

    pub(crate) fn plain() -> Fake {
        Fake {
            bump: 0,
            dz: true,
            tweak: Tweak::None,
        }
    }

    pub(crate) fn header() -> Header {
        Header {
            slide: "synthetic/fake".into(),
            commit: "cf98f81".into(),
            build: Build::this("rust", "rust"),
            seed: 1,
            centre: None,
        }
    }

    /// A recording written, read back and replayed on the same reader has no mismatch.
    #[test]
    fn a_replay_of_the_same_reader_matches() {
        let src = plain();
        let rec = record(&src, &header());
        let text = json::write(&rec);
        let back = json::parse(&text).unwrap();
        assert_eq!(back, rec);
        let again = replay(&src, &back, &header().build).unwrap();
        assert_eq!(compare(&back, &again), vec![]);
        // failures were recorded (random regions over 1500 wide, a Deep Zoom tile)
        assert!(text.contains("\"error\": \"RegionTooLarge\""), "{text}");
        assert!(text.contains("\"error\": \"Corrupt\""), "{text}");
    }

    /// One changed pixel is found, in every read that covers it, and named by its request.
    #[test]
    fn a_changed_pixel_is_found() {
        let rec = record(&plain(), &header());
        let other = replay(&Fake { bump: 1, ..plain() }, &rec, &header().build).unwrap();
        let m = compare(&rec, &other);
        assert!(!m.is_empty());
        assert!(m.iter().all(|m| m.at.starts_with("reads[")), "{m:?}");
        assert!(
            m.iter()
                .any(|m| m.at.contains("(level 0, 512 x 512 at 0, 0).rgb")),
            "{m:?}"
        );
        // the origin's RGB and RGBA both
        assert!(m.iter().any(|m| m.at.ends_with(".rgba")));
    }

    /// What is not a pixel of a read is compared too: each tweak is found, where it is.
    #[rstest]
    #[case::property_value(Tweak::Property, "properties")]
    #[case::property_added(Tweak::ExtraProperty, "properties")]
    #[case::associated_missing(Tweak::NoAssociated, "associated")]
    #[case::associated_pixel(Tweak::AssociatedPixel, "associated[0]")]
    #[case::level_size(Tweak::Geometry, "levels[1]")]
    #[case::level_downsample(Tweak::Downsample, "levels[1]")]
    #[case::icc_added(Tweak::Icc, "icc")]
    #[case::data_regions(Tweak::DataRegions, "data_regions[")]
    #[case::format(Tweak::Format, "format")]
    fn a_difference_outside_the_reads_is_found(#[case] tweak: Tweak, #[case] at: &str) {
        let rec = record(&plain(), &header());
        let other = replay(&Fake { tweak, ..plain() }, &rec, &header().build).unwrap();
        let m = compare(&rec, &other);
        assert!(!m.is_empty(), "{tweak:?} was not found");
        assert!(m.iter().any(|m| m.at.starts_with(at)), "{tweak:?}: {m:?}");
        // and nothing else differs: the pixels of the reads are the same
        assert!(m.iter().all(|m| !m.at.starts_with("reads[")), "{m:?}");
    }

    /// A slide with an ICC profile: the same profile matches, another one does not, and
    /// neither does a slide without one.
    #[test]
    fn icc_profiles_are_compared() {
        let with = Fake {
            tweak: Tweak::Icc,
            ..plain()
        };
        let rec = record(&with, &header());
        assert!(
            json::write(&rec).contains("\"icc\": \"blake3:"),
            "the profile is hashed"
        );
        let same = replay(&with, &rec, &header().build).unwrap();
        assert_eq!(compare(&rec, &same), vec![]);
        for tweak in [Tweak::OtherIcc, Tweak::None] {
            let other = replay(&Fake { tweak, ..plain() }, &rec, &header().build).unwrap();
            let m = compare(&rec, &other);
            assert!(m.iter().any(|m| m.at == "icc"), "{tweak:?}: {m:?}");
        }
    }

    /// A recording of another build is refused, and a missing Deep Zoom is one mismatch.
    #[test]
    fn other_builds_and_missing_deepzoom() {
        let rec = record(&plain(), &header());
        let other = replay(&plain(), &rec, &Build::this("turbojpeg", "openjpeg")).unwrap();
        let m = compare(&rec, &other);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].at, "build");
        let no_dz = replay(
            &Fake {
                dz: false,
                ..plain()
            },
            &rec,
            &header().build,
        )
        .unwrap();
        let m = compare(&rec, &no_dz);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].at, "deepzoom");
    }

    /// A slide that failed to open records the failure only; a success against it is a
    /// mismatch.
    #[test]
    fn open_failures() {
        let f = Failure {
            kind: "UnknownFormat".into(),
            message: "<slide>: unknown".into(),
        };
        let a = open_failed(&header(), &f);
        let b = open_failed(
            &header(),
            &Failure {
                kind: "Corrupt".into(),
                message: "other".into(),
            },
        );
        assert_eq!(compare(&a, &b), vec![]);
        let ok = record(
            &Fake {
                dz: false,
                ..plain()
            },
            &header(),
        );
        assert!(!compare(&a, &ok).is_empty());
    }

    #[test]
    fn a_hash_in_pieces_is_the_hash_of_the_whole() {
        let bytes: Vec<u8> = (0..200_000u32)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let mut h = super::StreamHash::default();
        h.update(&bytes[..7]);
        h.update_reader(&bytes[7..]).unwrap();
        assert_eq!(h.finish(), hash(&bytes));
    }

    #[test]
    fn hashes_are_short_and_stable() {
        let h = hash(b"abc");
        assert_eq!(h, "blake3:6437b3ac38465133ffb63b75273a8db5");
        assert_eq!(h.len(), 7 + 32);
    }
}
