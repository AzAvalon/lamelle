//! What the tests of the drivers share: a slide with a method per call, the store a
//! slide is read from, pixels against a pattern, and a slide against the recorded answers.

use std::collections::BTreeMap;
#[cfg(feature = "object-store")]
use std::{path::Path, sync::Arc};

use lamelle_testkit::{
    slides::{TempDir, pixel},
    tiff::{px, write},
};

use super::stored::Stored;
#[cfg(feature = "object-store")]
use crate::api::Engine;
use crate::{
    Error, Level, Location, ReadRequest, Result, api, core::geom::Region, test_support::engine,
};

/// The pixels of a read, RGB.
#[derive(Debug)]
pub(crate) struct Image {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Image {
    fn of(i: &api::Image) -> Image {
        Image {
            width: i.width(),
            height: i.height(),
            data: i.as_bytes().to_vec(),
        }
    }

    pub fn at(&self, x: u32, y: u32) -> [u8; 3] {
        let i = ((y * self.width + x) * 3) as usize;
        self.data[i..i + 3].try_into().unwrap()
    }
}

/// A slide with a method per call.
pub(crate) struct Slide(pub api::Slide);

impl Slide {
    pub fn open(at: impl Into<Location>) -> Result<Slide> {
        engine().open(at).map(Slide)
    }

    pub fn flavor(&self) -> &str {
        self.0.info().flavor
    }

    pub fn levels(&self) -> &[Level] {
        self.0.levels()
    }

    /// Width and height of level 0.
    pub fn dimensions(&self) -> (u64, u64) {
        (self.levels()[0].width, self.levels()[0].height)
    }

    pub fn properties(&self) -> &BTreeMap<String, String> {
        self.0.properties()
    }

    pub fn read_region(&self, level: usize, x: i64, y: i64, w: u32, h: u32) -> Result<Image> {
        let read = self.0.read(ReadRequest::at_level(level, x, y, w, h))?;
        Ok(Image::of(&read))
    }

    pub fn data_regions(&self, level: usize) -> Result<Vec<Region>> {
        self.0.data_regions(level)
    }

    pub fn associated_images(&self) -> Vec<String> {
        self.0.associated().iter().map(|a| a.name.clone()).collect()
    }

    pub fn read_associated_image(&self, name: &str) -> Result<Image> {
        Ok(Image::of(&self.0.read_associated(name)?))
    }
}

/// The error opening the slide at `at`: it must not open.
pub(crate) fn refused_at(at: impl Into<Location>) -> Error {
    match engine().open(at) {
        Ok(s) => panic!("opened as {}", s.info().flavor),
        Err(e) => e,
    }
}

/// `bytes` written as the file `name` and opened.
pub(crate) fn open_ok(name: &str, bytes: &[u8]) -> (api::Slide, TempDir) {
    let (p, dir) = write(name, bytes);
    let s = engine().open(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
    (s, dir)
}

/// The error opening `bytes` written as the file `name`.
pub(crate) fn open_err(name: &str, bytes: &[u8]) -> Error {
    let (p, _dir) = write(name, bytes);
    refused_at(&p)
}

/// The error under any number of [`Error::Shared`].
pub(crate) fn unshared(e: &Error) -> &Error {
    match e {
        Error::Shared(inner) => unshared(inner),
        e => e,
    }
}

/// Width and height of each level.
pub(crate) fn sizes(s: &api::Slide) -> Vec<(u64, u64)> {
    s.levels().iter().map(|l| (l.width, l.height)).collect()
}

/// The names of the associated images.
pub(crate) fn names(s: &api::Slide) -> Vec<&str> {
    s.associated().iter().map(|a| a.name.as_str()).collect()
}

/// Every pixel of `img`, read at (`x`, `y`), against `want(level x, level y)`.
pub(crate) fn check(img: &Image, x: i64, y: i64, want: impl Fn(i64, i64) -> [u8; 3]) {
    for yy in 0..img.height {
        for xx in 0..img.width {
            let (lx, ly) = (x + i64::from(xx), y + i64::from(yy));
            assert_eq!(img.at(xx, yy), want(lx, ly), "pixel ({lx}, {ly})");
        }
    }
}

/// Every pixel of a window of `level` against `want(x, y)` (`None`: white).
pub(crate) fn check_window(
    s: &api::Slide,
    level: usize,
    (x, y, w, h): (i64, i64, u32, u32),
    want: impl Fn(i64, i64) -> Option<[u8; 3]>,
) {
    let img = s.read(ReadRequest::at_level(level, x, y, w, h)).unwrap();
    check(&Image::of(&img), x, y, |x, y| {
        want(x, y).unwrap_or([255; 3])
    });
}

/// The pattern of [`px`] sampled every `scale` pixels inside a level of `w` x `h`.
pub(crate) fn pattern(w: u32, h: u32, scale: u32) -> impl Fn(i64, i64) -> Option<[u8; 3]> {
    move |x, y| {
        (x >= 0 && y >= 0 && x < i64::from(w) && y < i64::from(h))
            .then(|| px(x as u32 * scale, y as u32 * scale))
    }
}

/// Every pixel of a window of `level` against the pattern of [`pixel`] sampled every `scale` pixels.
pub(crate) fn check_region(s: &api::Slide, level: usize, scale: i64, window: (i64, i64, u32, u32)) {
    check_window(s, level, window, |x, y| Some(pixel(x * scale, y * scale)));
}

/// `s` against the recorded answers `gold`: levels, properties, associated images, and the
/// `windows` of each level, cold then warm. What failed when it was recorded must fail.
pub(crate) fn same_slide(
    gold: &Stored,
    s: &api::Slide,
    how: &str,
    windows: impl Fn(&Level) -> Vec<(i64, i64, u32, u32)>,
) {
    let geometry = s
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height));
    let recorded = gold
        .levels()
        .iter()
        .map(|l| (l.width, l.height, l.downsample, l.tile_width, l.tile_height));
    assert_eq!(
        geometry.collect::<Vec<_>>(),
        recorded.collect::<Vec<_>>(),
        "{how}"
    );
    assert_eq!(s.properties(), gold.properties(), "{how}");
    assert_eq!(names(s), gold.associated_images(), "{how}");
    for name in names(s) {
        match (s.read_associated(name), gold.read_associated_image(name)) {
            (Ok(a), Ok(b)) => {
                assert_eq!((a.width(), a.height()), (b.width, b.height), "{how} {name}");
                assert!(a.as_bytes() == b.data, "{how} {name}");
            }
            (Err(_), Err(_)) => {}
            (a, b) => panic!("{how} {name}: {:?}, recorded {:?}", a.err(), b.err()),
        }
    }
    for pass in ["cold", "warm"] {
        for (level, l) in s.levels().iter().enumerate() {
            for (x, y, w, h) in windows(l) {
                let got = s.read(ReadRequest::at_level(level, x, y, w, h));
                let want = gold.read_region(level, x, y, w, h);
                let what = format!("{how} {pass} level {level} window {x},{y} {w}x{h}");
                match (got, want) {
                    (Ok(a), Ok(b)) => assert!(a.as_bytes() == b.data, "{what}"),
                    (Err(_), Err(_)) => {}
                    (a, b) => panic!("{what}: {:?}, recorded {:?}", a.err(), b.err()),
                }
            }
        }
    }
}

/// Windows about the edges and the middle of `level`.
pub(crate) fn around(level: &Level) -> Vec<(i64, i64, u32, u32)> {
    let (w, h) = (level.width as i64, level.height as i64);
    vec![
        (-3, -5, 20, 30),
        (w / 2 - 3, h / 2 - 7, 9, 17),
        (w - 2, h - 2, 5, 5),
    ]
}

/// The data regions of every level of `s` against the recorded ones.
pub(crate) fn same_regions(gold: &Stored, s: &api::Slide, how: &str) {
    for level in 0..s.levels().len() {
        let got = s.data_regions(level).unwrap();
        let got = got.iter().map(|r| (r.x, r.y, r.width, r.height));
        let want = gold.data_regions(level).unwrap();
        let want = want.iter().map(|r| (r.x, r.y, r.width, r.height));
        assert!(got.eq(want), "{how} regions of level {level}");
    }
}

/// The files below `dir`, named from there behind `prefix` (empty, or ending with `/`).
#[cfg(feature = "object-store")]
pub(crate) fn files_below(dir: &Path, prefix: &str) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = format!("{prefix}{}", entry.file_name().to_str().unwrap());
        if entry.path().is_dir() {
            files.extend(files_below(&entry.path(), &format!("{name}/")));
        } else {
            files.push((name, std::fs::read(entry.path()).unwrap()));
        }
    }
    files
}

/// `files` in a new store in memory on `engine`; the location of `key` in it.
#[cfg(feature = "object-store")]
pub(crate) fn in_store(
    engine: &Engine,
    files: impl IntoIterator<Item = (String, Vec<u8>)>,
    key: &str,
) -> Location {
    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as Key};

    use crate::core::task::block_on;

    let store = Arc::new(InMemory::new());
    for (name, bytes) in files {
        block_on(store.put(&Key::from(name), bytes.into())).unwrap();
    }
    // a host of its own while the engine holds the store
    let host = format!("mem://slides-{:p}", Arc::as_ptr(&store));
    let store: Arc<dyn ObjectStore> = store;
    engine.remotes().with_client(&host, store).unwrap();
    Location::Url(format!("{host}/{key}"))
}

/// The most memory the process ever held (Linux).
#[cfg(target_os = "linux")]
pub(crate) fn peak_bytes() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let peak = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    peak.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        << 10
}
