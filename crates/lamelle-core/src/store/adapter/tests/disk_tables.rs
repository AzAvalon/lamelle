//! The frame index of a DICOM file without an offset table, kept in the disk cache
//! (`DiskCache::keep`): the first open costs what it does without it, the next ones do not read
//! the pixel data back for it, and one that is damaged, planted, missing or of another version is
//! built again: the pixels are the slide's.
#![cfg(unix)]

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use lamelle_testkit::{
    dicom::{Dcm, RLE},
    slides::private_dir,
};
use rstest::rstest;

use crate::{
    ByteSize,
    store::{
        DiskCache,
        adapter::faulty::{Faulty, counted, engine_over, engine_over_unprefetched},
    },
};

const SIDE: u32 = 1024;

/// The slide, 64 frames without an offset table (3 MB); its frames start at `first`.
fn slide(first: usize) -> Vec<u8> {
    Dcm {
        tile: (128, 128),
        total: (SIDE, SIDE),
        frames: 64,
        first,
        ..Dcm::new(RLE)
    }
    .bytes()
}

fn store_with(slide: Vec<u8>) -> Arc<Faulty> {
    let store = Faulty::new();
    store.put("a.dcm", slide);
    store
}

/// A scratch directory of the test's own, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("lamelle-kept-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What one engine on the cache in `dir` did: the pixels of two tiles far apart, the ranges it
/// asked the store for, and the bytes it read from disk.
struct Opened {
    pixels: Vec<Vec<u8>>,
    asked: Vec<Range<u64>>,
    from_disk: u64,
}

/// Opens the slide on an engine of its own, as another process would, and reads it.
fn open(store: &Arc<Faulty>, dir: &Path) -> Opened {
    let before = store.ranges().len();
    let cache = DiskCache::new(dir).keep(true);
    let opts = counted().readahead(ByteSize::ZERO).disk_cache(Some(cache));
    let engine = engine_over_unprefetched("b", Arc::clone(store), opts);
    let s = engine.open("mem://b/a.dcm").unwrap();
    let pixels = [0, i64::from(SIDE) - 128]
        .map(|at| {
            let r = crate::ReadRequest::at_level(0, at, at, 128, 128);
            s.read(r).unwrap().into_bytes()
        })
        .to_vec();
    let from_disk = engine.stats().store.unwrap().disk_hit_bytes;
    drop(s);
    drop(engine);
    let mut asked = store.ranges().split_off(before);
    asked.sort_by_key(|r| (r.start, r.end));
    Opened {
        pixels,
        asked,
        from_disk,
    }
}

/// The pixels without a disk cache.
fn expected(store: &Arc<Faulty>) -> Vec<Vec<u8>> {
    let engine = engine_over("b", Arc::clone(store), counted());
    let s = engine.open("mem://b/a.dcm").unwrap();
    [0, i64::from(SIDE) - 128]
        .map(|at| {
            let r = crate::ReadRequest::at_level(0, at, at, 128, 128);
            s.read(r).unwrap().into_bytes()
        })
        .to_vec()
}

/// The file of the frame index in the cache: the one that is not of the slide's size.
fn table_file(dir: &Path, slide: usize) -> Option<PathBuf> {
    std::fs::read_dir(private_dir(dir))
        .ok()?
        .filter_map(|e| Some(e.ok()?.path()))
        .find(|p| {
            p.extension().is_none()
                && p.file_name().is_some_and(|n| n.len() == 32)
                && std::fs::symlink_metadata(p).is_ok_and(|m| m.len() != slide as u64)
        })
}

/// What is done to the frame index between two opens.
#[derive(Debug, PartialEq)]
enum Harm {
    None,
    /// A byte of it changed.
    Damaged,
    /// Its file cut short.
    Cut,
    /// Its file gone.
    Removed,
    /// Its file replaced by a link to another one.
    Linked,
}

/// The second open reads the index, not the pixel data, from disk; when the index is not what
/// was kept, it is built again and the open after that one finds it (not where a link was put, which
/// is left alone and never followed). Never another pixel, and no
/// more bytes asked of the store.
#[rstest]
#[timeout(Duration::from_secs(60))]
fn the_next_open_takes_the_kept_index(
    #[values(Harm::None, Harm::Damaged, Harm::Cut, Harm::Removed, Harm::Linked)] harm: Harm,
) {
    let t = Scratch::new(&format!("{harm:?}"));
    let (cache, victim) = (t.0.join("cache"), t.0.join("victim"));
    let bytes = slide(0);
    let len = bytes.len();
    let store = store_with(bytes);
    let pixels = expected(&store);
    assert_eq!(open(&store, &cache).pixels, pixels);

    let file = table_file(&cache, len).expect("the index is kept");
    std::fs::write(&victim, b"not the cache's").unwrap();
    match harm {
        Harm::None => {}
        Harm::Damaged => {
            use std::os::unix::fs::FileExt;
            let f = std::fs::File::options().write(true).open(&file).unwrap();
            f.write_all_at(&[0xff; 4], 40).unwrap();
        }
        Harm::Cut => {
            let f = std::fs::File::options().write(true).open(&file).unwrap();
            f.set_len(20).unwrap();
        }
        Harm::Removed => std::fs::remove_file(&file).unwrap(),
        Harm::Linked => {
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(&victim, &file).unwrap();
        }
    }
    let second = open(&store, &cache);
    assert_eq!(second.pixels, pixels, "{harm:?}");
    assert_eq!(second.asked.len(), 1, "the request of the open");
    let walked = second.from_disk > len as u64 / 2;
    assert_eq!(walked, harm != Harm::None, "{} bytes", second.from_disk);
    let third = open(&store, &cache);
    assert_eq!(third.pixels, pixels);
    let walked = third.from_disk > len as u64 / 2;
    assert_eq!(walked, harm == Harm::Linked, "{} bytes", third.from_disk);
    assert_eq!(std::fs::read(&victim).unwrap(), b"not the cache's");
}

/// The first open asks the store for the same ranges, and none more, as one whose index cannot
/// be kept (its file's name is taken by a directory).
#[rstest]
#[timeout(Duration::from_secs(60))]
fn the_first_open_costs_nothing_more() {
    let t = Scratch::new("first");
    let bytes = slide(0);
    let len = bytes.len();
    let store = store_with(bytes);
    let (a, b) = (t.0.join("a"), t.0.join("b"));
    let first = open(&store, &a);
    let name = table_file(&a, len).unwrap();
    // the directory of the second cache, closed to others as the cache makes it
    std::fs::create_dir_all(private_dir(&b)).unwrap();
    std::fs::set_permissions(
        private_dir(&b),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    std::fs::create_dir(private_dir(&b).join(name.file_name().unwrap())).unwrap();
    let without = open(&store, &b);
    assert_eq!(without.pixels, first.pixels);
    assert_eq!(without.asked, first.asked);
    let again = open(&store, &b);
    assert!(again.from_disk > len as u64 / 2, "an index was kept");
}

/// An object replaced by one of the same size is another version: the index kept for the one
/// before is not taken.
#[rstest]
#[timeout(Duration::from_secs(60))]
fn another_version_has_its_own_index() {
    let t = Scratch::new("version");
    let store = store_with(slide(0));
    store.set_etag(Some("\"one\""));
    let one = open(&store, &t.0);
    let other = slide(100);
    let len = other.len() as u64;
    store.put("a.dcm", other);
    store.set_etag(Some("\"two\""));
    let two = open(&store, &t.0);
    assert_ne!(two.pixels, one.pixels);
    assert_eq!(two.pixels, expected(&store));
    let bytes = |o: &Opened| o.asked.iter().map(|r| r.end - r.start).sum::<u64>();
    assert!(bytes(&two) > len / 2, "read from the store");
}

/// Without a strong entity tag, or with a directory that cannot be used, nothing is kept and the
/// slide is read as ever.
#[rstest]
#[case::no_tag(None, true)]
#[case::weak_tag(Some("W/\"one\""), true)]
#[case::no_directory(Some("\"one\""), false)]
#[timeout(Duration::from_secs(60))]
fn an_index_that_cannot_be_kept_changes_nothing(
    #[case] etag: Option<&str>,
    #[case] directory: bool,
) {
    let t = Scratch::new(&format!("none-{}-{directory}", etag.is_some()));
    let cache = t.0.join("cache");
    if !directory {
        std::fs::write(&cache, b"not a directory").unwrap();
    }
    let bytes = slide(0);
    let len = bytes.len();
    let store = store_with(bytes);
    store.set_etag(etag);
    let pixels = expected(&store);
    for _ in 0..2 {
        let o = open(&store, &cache);
        assert_eq!(o.pixels, pixels);
        assert_eq!(o.from_disk, 0);
        assert_eq!(table_file(&cache, len), None);
    }
}
