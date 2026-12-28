//! The OME-Zarr driver on images written by the test kit: every layout and codec, from memory,
//! from files and from a store; what is not stored; metadata and shards that are damaged, hostile
//! or not supported.

use std::{io::Write, sync::Arc};

use bytes::Bytes;
use lamelle_testkit::{
    slides::TempDir,
    zarr::{BYTES, ZARR_DIR, Zarr, with_crc32c, zarr_pixel},
};
use rstest::rstest;

#[cfg(feature = "deepzoom")]
use crate::deepzoom::{DeepZoom, DeepZoomOptions};
use crate::{
    ByteSize, Container, Engine, Error, ErrorKind, Limits, Location, MemBlob, MemDir, OpenOptions,
    PixelFormat, ReadRequest, Result, Slide, ZarrCodec,
    core::{chunk::SlideId, geom::Rect, plan, task::block_on, tuning::Tuning},
    test_support::engine,
};

type Files = Vec<(String, Vec<u8>)>;

fn memory(files: &Files, path: &str) -> Location {
    let mut dir = MemDir::new();
    for (name, bytes) in files {
        dir.insert(name, Arc::new(MemBlob::new(bytes.clone())))
            .unwrap();
    }
    Location::Dir(Arc::new(dir), path.into())
}

fn open_files(files: &Files) -> Result<Slide> {
    engine().open(memory(files, ZARR_DIR))
}

fn open(z: &Zarr) -> Result<Slide> {
    open_files(&z.files())
}

/// The error of an image whose documents have `from` replaced by `to`.
fn refusal(z: &Zarr, from: &str, to: &str) -> Error {
    let mut files = z.files();
    let mut n = 0;
    for (path, bytes) in &mut files {
        if path.ends_with("zarr.json") {
            let text = String::from_utf8(std::mem::take(bytes)).unwrap();
            n += text.matches(from).count();
            *bytes = text.replace(from, to).into_bytes();
        }
    }
    assert!(n > 0, "{from:?} is in no document");
    match open_files(&files) {
        Err(e) => e,
        Ok(s) => s
            .read(ReadRequest::at_level(0, 0, 0, 100, 70))
            .expect_err("an image that is refused"),
    }
}

/// Every pixel of every level is the sample's, but those of the chunks `z` does not store, which
/// are of its fill value.
fn check(s: &Slide, z: &Zarr) {
    check_pixels(s, z, zarr_pixel);
}

/// [`check`], of an image whose stored chunks hold `pixel` of a level, a column and a row.
fn check_pixels(s: &Slide, z: &Zarr, pixel: impl Fn(usize, u32, u32) -> [u8; 3]) {
    let sizes: Vec<_> = s.levels().iter().map(|l| (l.width, l.height)).collect();
    let want: Vec<_> = z
        .levels
        .iter()
        .map(|&(w, h)| (u64::from(w), u64::from(h)))
        .collect();
    assert_eq!(sizes, want);
    for (level, &(w, h)) in z.levels.iter().enumerate() {
        let img = s.read(ReadRequest::at_level(level, 0, 0, w, h)).unwrap();
        let pixels = img.as_bytes().as_chunks::<3>().0;
        for (i, px) in pixels.iter().enumerate() {
            let (x, y) = (i as u32 % w, i as u32 / w);
            let mut want = pixel(level, x, y);
            for (c, want) in want.iter_mut().enumerate() {
                let c = if z.planes_apart { c as u32 } else { 0 };
                if (z.is_missing)(level, x / z.chunk.0, y / z.chunk.1, c) {
                    *want = z.fill;
                }
            }
            assert_eq!(*px, want, "level {level} pixel ({x}, {y})");
        }
    }
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    w.write_all(data).unwrap();
    w.finish().unwrap()
}

fn zstd(data: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(data, 1).unwrap()
}

fn png(samples: &[u8], w: u32, h: u32, colors: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, w, h);
    e.set_color(if colors == 3 {
        png::ColorType::Rgb
    } else {
        png::ColorType::Grayscale
    });
    let mut e = e.write_header().unwrap();
    e.write_image_data(samples).unwrap();
    e.finish().unwrap();
    out
}

fn webp(samples: &[u8], w: u32, h: u32, _: u32) -> Vec<u8> {
    let mut out = Vec::new();
    image_webp::WebPEncoder::new(&mut out)
        .encode(samples, w, h, image_webp::ColorType::Rgb8)
        .unwrap();
    out
}

fn packed(codecs: &str, encode: lamelle_testkit::zarr::Encode) -> Zarr {
    Zarr {
        codecs: codecs.into(),
        encode,
        ..Zarr::default()
    }
}

/// Plain samples, then each byte codec and their chains.
fn of_bytes(codec: &str) -> Zarr {
    match codec {
        "bytes" => Zarr::default(),
        "zstd" => packed(
            r#"{"name":"bytes","configuration":{"endian":"little"}},{"name":"zstd","configuration":{"level":3,"checksum":false}}"#,
            |s, _, _, _| zstd(s),
        ),
        "gzip" => packed(
            r#"{"name":"bytes"},{"name":"gzip","configuration":{"level":5}}"#,
            |s, _, _, _| gzip(s),
        ),
        "crc32c" => packed(r#"{"name":"bytes"},{"name":"crc32c"}"#, |s, _, _, _| {
            with_crc32c(s.to_vec())
        }),
        "zstd+crc32c" => packed(
            r#""bytes",{"name":"zstd"},{"name":"crc32c"}"#,
            |s, _, _, _| with_crc32c(zstd(s)),
        ),
        "crc32c+zstd+gzip" => packed(
            r#""bytes","crc32c",{"name":"zstd"},{"name":"gzip"}"#,
            |s, _, _, _| gzip(&zstd(&with_crc32c(s.to_vec()))),
        ),
        other => panic!("{other}"),
    }
}

/// `z`, stored as `layout` says.
fn laid_out(z: Zarr, layout: &str) -> Zarr {
    match layout {
        "files" => z,
        "dotted" => Zarr {
            keys: r#"{"name":"v2"}"#.into(),
            ..z
        },
        "shards" => Zarr {
            shard: Some((3, 2)),
            ..z
        },
        "index first" => Zarr {
            shard: Some((2, 2)),
            index_at_start: true,
            index_checksum: false,
            singles: vec!["t"],
            ..z
        },
        "colours first" => Zarr {
            axes: "cyx",
            singles: vec!["t", "z"],
            ..z
        },
        "planes" => Zarr {
            axes: "cyx",
            planes_apart: true,
            ..z
        },
        "planes in shards" => Zarr {
            axes: "cyx",
            planes_apart: true,
            shard: Some((2, 3)),
            ..z
        },
        "planes of pixels in shards" => Zarr {
            planes_apart: true,
            shard: Some((2, 1)),
            ..z
        },
        other => panic!("{other}"),
    }
}

#[rstest]
fn reads_every_layout_of_samples(
    #[values(
        "files",
        "dotted",
        "shards",
        "index first",
        "colours first",
        "planes",
        "planes in shards",
        "planes of pixels in shards"
    )]
    layout: &str,
    #[values("bytes", "zstd", "gzip", "crc32c", "zstd+crc32c", "crc32c+zstd+gzip")] codec: &str,
) {
    let z = laid_out(of_bytes(codec), layout);
    check(&open(&z).unwrap(), &z);
}

/// Images as chunks, under their own names and those imagecodecs writes; a PNG also of one colour.
#[rstest]
#[case::png(r#"{"name":"png"}"#, png, "files")]
#[case::png_in_shards(
    r#"{"name":"imagecodecs_png","configuration":{"level":1}}"#,
    png,
    "shards"
)]
#[case::png_planes(r#"{"name":"png"}"#, png, "planes")]
#[case::webp(r#"{"name":"webp"}"#, webp, "index first")]
#[case::webp_in_shards(r#"{"name":"imagecodecs_webp"}"#, webp, "shards")]
#[case::png_checked(r#"{"name":"png"},{"name":"crc32c"}"#,
    |s: &[u8], w: u32, h: u32, c: u32| with_crc32c(png(s, w, h, c)), "files")]
fn reads_images(
    #[case] codecs: &str,
    #[case] encode: lamelle_testkit::zarr::Encode,
    #[case] layout: &str,
) {
    let z = laid_out(packed(codecs, encode), layout);
    check(&open(&z).unwrap(), &z);
}

/// The first of the test kit's JPEG tiles, of 64 x 64 pixels.
fn jpeg_tile() -> Vec<u8> {
    let b = include_bytes!("../../../../lamelle-testkit/data/codec/jpeg444.bin");
    let len = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
    b[4..4 + len].to_vec()
}

/// JPEG chunks: their pixels whole, a quarter of them, and through a checksum.
#[rstest]
fn reads_jpeg(#[values(false, true)] checked: bool) {
    let mut z = packed(
        r#"{"name":"jpeg","configuration":{"quality":80,"encoded_color_space":"ycbcr","decoded_color_space":"rgb"}}"#,
        |_, _, _, _| jpeg_tile(),
    );
    if checked {
        z = packed(r#""imagecodecs_jpeg","crc32c""#, |_, _, _, _| {
            with_crc32c(jpeg_tile())
        });
    }
    (z.levels, z.chunk) = (vec![(128, 64)], (64, 64));
    let s = open(&z).unwrap();
    let mut decoder = lamelle_jpeg_pixels(&jpeg_tile());
    let img = s.read(ReadRequest::at_level(0, 64, 0, 64, 64)).unwrap();
    assert!(img.as_bytes() == &decoder[..]);
    let reduced = s
        .read(ReadRequest::at_level(0, 0, 0, 32, 32).with_reduce(1))
        .unwrap();
    assert_eq!(reduced.as_bytes().len(), 32 * 32 * 3);
    // the same chunk twice in the level
    let img = s.read(ReadRequest::at_level(0, 0, 0, 64, 64)).unwrap();
    assert!(img.as_bytes() == &decoder[..]);
    decoder.clear();
}

/// The pixels of a JPEG image, as lamelle reads the image of a TIFF tile.
fn lamelle_jpeg_pixels(image: &[u8]) -> Vec<u8> {
    use crate::{
        codecs::CodecSet,
        core::{
            buf::BufPool,
            chunk::Chunk,
            error::ChunkAt,
            geom::Size,
            source::{Codec, DecodeCx, DecodeReq, Decoders, FrameRule, JpegColor},
        },
    };
    let codec = Codec::Jpeg {
        tables: None,
        color: JpegColor::Auto,
        invert: false,
        frame: FrameRule::Exact,
        overwritten_absent: false,
    };
    let req = DecodeReq {
        reduce: 0,
        expect: Size { w: 64, h: 64 },
        at: ChunkAt {
            image: 0,
            level: 0,
            index: 0,
        },
        region: None,
    };
    let (bufs, limits) = (BufPool::new(0), Limits::DEFAULT);
    let cx = DecodeCx {
        bufs: &bufs,
        limits: &limits,
    };
    let parts = [Bytes::copy_from_slice(image)];
    match CodecSet::new().decode(&codec, &parts, &req, &cx).unwrap() {
        Chunk::U8 { data, .. } => data.to_vec(),
        _ => panic!("RGB pixels"),
    }
}

#[test]
fn describes_the_image() {
    let z = Zarr {
        fill: 7,
        attributes: r#""scanner":{"name":"A1","year":2024,"parts":[1],"calibrated":true},"#.into(),
        ..Zarr::default()
    };
    let s = open(&z).unwrap();
    let info = s.info();
    assert_eq!(info.container, Container::Zarr);
    assert_eq!((info.vendor, info.flavor), (None, "ome-zarr"));
    assert_eq!(info.mpp, Some((0.25, 0.25)));
    assert_eq!(info.background, [7; 3]);
    let l = &s.levels()[1];
    assert_eq!((l.downsample, l.tile_width, l.tile_height), (2.0, 32, 32));
    let p = s.properties();
    for (k, v) in [
        ("openslide.vendor", "ome-zarr"),
        ("openslide.mpp-x", "0.25"),
        ("ome.name", "sample"),
        ("ome.version", "0.5"),
        ("zarr.scanner.name", "A1"),
        ("zarr.scanner.year", "2024"),
        ("zarr.scanner.calibrated", "true"),
    ] {
        assert_eq!(p.get(k).map(String::as_str), Some(v), "{k}");
    }
    assert!(!p.contains_key("zarr.scanner.parts"));
    assert!(s.associated().is_empty());
}

/// The image is opened by its directory or its `zarr.json`, at the top of a place or below it, from
/// files too, and as the first series of a bioformats2raw layout.
#[test]
fn opens_by_its_directory_or_its_document() {
    let z = Zarr::default();
    let files = z.files();
    check(
        &engine().open(memory(&files, "s.zarr/zarr.json")).unwrap(),
        &z,
    );
    let at_top = |under: &str| -> Files {
        files
            .iter()
            .map(|(p, b)| (p.replacen("s.zarr/", under, 1), b.clone()))
            .collect()
    };
    check(
        &engine().open(memory(&at_top(""), "zarr.json")).unwrap(),
        &z,
    );
    let deep = at_top("a/b/s.zarr/");
    check(&engine().open(memory(&deep, "a/b/s.zarr")).unwrap(), &z);

    let mut series = at_top("a.zarr/0/");
    let group = r#"{"zarr_format":3,"node_type":"group","attributes":{"ome":{"version":"0.5","bioformats2raw.layout":3}}}"#;
    series.push(("a.zarr/zarr.json".into(), group.into()));
    check(&engine().open(memory(&series, "a.zarr")).unwrap(), &z);
    // a series that is a layout of series again
    let again = vec![
        ("a.zarr/zarr.json".to_string(), group.into()),
        ("a.zarr/0/zarr.json".to_string(), group.into()),
    ];
    let e = engine().open(memory(&again, "a.zarr")).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::BadInput);
}

fn write(files: &Files, to: &TempDir) {
    for (path, bytes) in files {
        let path = to.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
}

/// From files, more of them than are kept open: 27 x 24 chunks of 3 x 3 pixels.
#[test]
fn reads_from_files() {
    let z = Zarr {
        levels: vec![(80, 70), (40, 35)],
        chunk: (3, 3),
        ..Zarr::default()
    };
    let dir = TempDir::new("zarr");
    write(&z.files(), &dir);
    let s = engine().open(dir.0.join(ZARR_DIR).as_path()).unwrap();
    check(&s, &z);
    check(&s, &z);
    let by_document = dir.0.join(ZARR_DIR).join("zarr.json");
    check(&engine().open(by_document.as_path()).unwrap(), &z);
}

/// A file of the image that is replaced, or added, while the slide is open is an error once it is
/// opened again, not pixels of another version.
#[test]
fn a_file_changed_while_the_slide_is_open_is_an_error() {
    let z = Zarr {
        levels: vec![(40, 40)],
        chunk: (2, 2),
        is_missing: |_, x, y, _| (x, y) == (1, 0),
        ..Zarr::default()
    };
    let dir = TempDir::new("zarr-changed");
    write(&z.files(), &dir);
    let engine = Engine::builder()
        .threads(2)
        .tile_cache(0)
        .metadata_cache(0)
        .build()
        .unwrap();
    let s = engine.open(dir.0.join(ZARR_DIR).as_path()).unwrap();
    let whole = || s.read(ReadRequest::at_level(0, 0, 0, 40, 40));
    whole().unwrap();
    let file = |x: u32| dir.0.join(ZARR_DIR).join(format!("0/c/0/{x}/0"));
    std::fs::write(file(0), [1; 13]).unwrap();
    assert_eq!(whole().unwrap_err().kind(), ErrorKind::Changed);
    std::fs::write(file(0), [1; 12]).unwrap();
    std::fs::create_dir_all(file(1).parent().unwrap()).unwrap();
    std::fs::write(file(1), [1; 12]).unwrap();
    assert_eq!(whole().unwrap_err().kind(), ErrorKind::Changed);
}

/// Through an object store: the same pixels, and a scan of the whole level.
#[cfg(feature = "object-store")]
#[rstest]
fn reads_from_a_store(#[values("files", "shards", "planes")] layout: &str) {
    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    let mut z = laid_out(of_bytes("zstd"), layout);
    z.is_missing = |_, x, y, _| (x, y) == (1, 1);
    let engine = engine();
    let mem = Arc::new(InMemory::new());
    for (path, bytes) in z.files() {
        let path = ObjPath::from(format!("slides/{path}"));
        block_on(mem.put(&path, bytes.into())).unwrap();
    }
    let store: Arc<dyn ObjectStore> = mem;
    engine.remotes().with_client("mem://zarr", store).unwrap();
    for path in ["s.zarr", "s.zarr/zarr.json"] {
        let url = format!("mem://zarr/slides/{path}");
        let s = engine.open(Location::Url(url)).unwrap();
        check(&s, &z);
        for y in (0..70).step_by(16) {
            for x in (0..100).step_by(16) {
                s.read(ReadRequest::at_level(0, x, y, 16, 16)).unwrap();
            }
        }
    }
}

/// A slide of more objects than a listing reads opens by its prefix from a store that lists every
/// object under it: the listing is given up, and its `zarr.json` asked for.
#[cfg(feature = "object-store")]
#[test]
fn a_slide_of_many_objects_opens_by_its_prefix() {
    let z = Zarr::default();
    let (engine, store) = stored("zarr-objects", &[("a.zarr", &z), ("b.zarr", &z)]);
    for n in 0..10_050 {
        store.put(&format!("a.zarr/0/c/9/{n}/0"), vec![0]);
    }
    for name in ["a.zarr", "b.zarr"] {
        let before = store.all_gets() + store.heads();
        let s = engine
            .open(Location::Url(format!("mem://zarr-objects/{name}")))
            .unwrap();
        // the prefix that is no object, then the documents of the group and of the two levels, each
        // opened then read, as nothing keeps its first bytes
        let requests = store.all_gets() + store.heads() - before;
        assert_eq!(requests, 1 + 2 * 3, "{name}");
        check(&s, &z);
    }
}

/// Credentials that may read the objects and not list them open the slide by its prefix. What is no
/// slide is still the error of the path given.
#[cfg(feature = "object-store")]
#[test]
fn a_prefix_that_may_not_be_listed_opens() {
    let z = Zarr::default();
    let (engine, store) = stored("zarr-unlisted", &[("a.zarr", &z)]);
    let open = |name: &str| engine.open(Location::Url(format!("mem://zarr-unlisted/{name}")));
    store.refuse(Some(("a.zarr", 403)));
    let s = open("a.zarr").unwrap();
    // listed once, then the three documents, each opened and read
    assert_eq!(
        (store.lists(), store.all_gets() + store.heads()),
        (1, 2 * 3)
    );
    check(&s, &z);
    check(&open("a.zarr/zarr.json").unwrap(), &z);

    store.refuse(Some(("b.zarr", 403)));
    let e = open("b.zarr").err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Caller);
    assert!(e.to_string().contains("b.zarr"), "{e}");
    assert!(!e.to_string().contains("zarr.json"), "{e}");
}

/// The pixels of Deep Zoom tiles and thumbnails, blocking or not.
#[cfg(feature = "deepzoom")]
fn overviews(s: &Slide, composed: bool) -> Vec<Vec<u8>> {
    let options = DeepZoomOptions::default().with_composed_levels(composed);
    let dz = DeepZoom::new(s, options).unwrap();
    let mut all = vec![
        dz.thumbnail(16, 16).unwrap(),
        dz.thumbnail(70, 70).unwrap(),
        block_on(dz.thumbnail_async(40, 40)).unwrap(),
    ];
    for level in 0..dz.level_count() {
        all.push(dz.tile(level, 0, 0).unwrap());
        all.push(block_on(dz.tile_async(level, 0, 0)).unwrap());
    }
    all.into_iter().map(|i| i.as_bytes().to_vec()).collect()
}

/// A read is made in bands when its pixels pass a share of the tile cache, and each band looks for
/// the files it needs: a read of many more bands than `plan_rounds` gives its pixels. Here bands of
/// a row of chunks, 25 of them or 13 of shards.
#[rstest]
fn a_read_of_many_bands_finds_its_files(
    #[values("files", "shards", "planes", "planes in shards")] layout: &str,
    #[values(0, 1 << 20)] tile_cache: u64,
) {
    let z = Zarr {
        levels: vec![(80, 200)],
        chunk: (8, 8),
        is_missing: |_, x, y, c| (x + y + c) % 7 == 3,
        ..laid_out(of_bytes("zstd"), layout)
    };
    let z = Zarr {
        shard: z.shard.map(|_| (2, 2)),
        ..z
    };
    let with_bands = |band_bytes: u64| {
        let tuning = Tuning {
            band_bytes,
            ..Tuning::default()
        };
        let builder = Engine::builder().threads(2).tuning(tuning);
        let engine = builder.tile_cache(tile_cache).build().unwrap();
        engine.open(memory(&z.files(), ZARR_DIR)).unwrap()
    };
    check(&with_bands(2000), &z);
    let whole = ReadRequest::at_level(0, 0, 0, 80, 200);
    let one = with_bands(1 << 20);
    let want = one.read(whole).unwrap();
    assert_eq!(block_on(with_bands(2000).read_async(whole)).unwrap(), want);
    #[cfg(feature = "deepzoom")]
    for composed in [false, true] {
        let same = overviews(&with_bands(2000), composed) == overviews(&one, composed);
        assert!(same, "composed: {composed}");
    }
}

/// The windows that take many bands with the settings of an engine: the default ones, and the
/// smaller tile caches of an engine given little memory.
#[rstest]
#[case::no_cache(0, 7_000)]
#[case::small_cache(32, 7_000)]
#[case::medium_cache(64, 10_000)]
fn a_large_window_is_read_with_a_small_tile_cache(#[case] mib: u64, #[case] side: u32) {
    let z = unstored(&[(side, side)], (256, 256));
    let engine = Engine::builder().threads(2).tile_cache(mib << 20);
    let s = engine.build().unwrap();
    let s = s.open(memory(&z.files(), ZARR_DIR)).unwrap();
    let got = s.read(ReadRequest::at_level(0, 0, 0, side, side)).unwrap();
    assert!(got.as_bytes().iter().all(|&b| b == 0));
}

/// An engine of two threads over the files of `slides`, each under its own name in one store, that
/// keeps no decoded pixels and no bytes.
#[cfg(feature = "object-store")]
fn stored(bucket: &str, slides: &[(&str, &Zarr)]) -> (Engine, Arc<crate::store::faulty::Faulty>) {
    let store = crate::store::faulty::Faulty::new();
    for (name, z) in slides {
        for (path, bytes) in z.files() {
            store.put(&path.replacen("s.zarr", name, 1), bytes);
        }
    }
    let engine = Engine::builder()
        .threads(2)
        .tile_cache(0)
        .store(crate::store::faulty::counted().block_cache_bytes(ByteSize::ZERO))
        .build()
        .unwrap();
    engine
        .remotes()
        .with_client(&format!("mem://{bucket}"), store.clone())
        .unwrap();
    (engine, store)
}

/// A store that refuses a chunk, or cannot answer, does not make it a chunk that is not stored: the
/// read fails, and gives the pixels once the store answers.
#[cfg(feature = "object-store")]
#[rstest]
fn a_chunk_the_store_refuses_is_an_error(
    #[values("files", "shards", "planes")] layout: &str,
    #[values((403, ErrorKind::Caller), (503, ErrorKind::Retryable))] refusal: (u16, ErrorKind),
) {
    let z = laid_out(Zarr::default(), layout);
    let (engine, store) = stored("zarr-refused", &[("a.zarr", &z)]);
    let s = engine
        .open(Location::Url("mem://zarr-refused/a.zarr".into()))
        .unwrap();
    let (status, kind) = refusal;
    store.refuse(Some(("/0/c/0/0/0", status)));
    let read = || s.read(ReadRequest::at_level(0, 0, 0, 100, 70));
    for _ in 0..2 {
        assert_eq!(read().unwrap_err().kind(), kind);
    }
    store.refuse(None);
    check(&s, &z);
}

/// A shard replaced in the store while the slide is open: an error, or the pixels of the shard
/// first seen, never those of the other with the index of this one.
#[cfg(feature = "object-store")]
#[test]
fn a_shard_replaced_in_the_store_is_an_error() {
    let inverted: lamelle_testkit::zarr::Encode =
        |s, _, _, _| gzip(&s.iter().map(|v| !v).collect::<Vec<_>>());
    let z = laid_out(of_bytes("gzip"), "shards");
    let other = Zarr {
        encode: inverted,
        ..z.clone()
    };
    let (engine, store) = stored("zarr-replaced", &[("a.zarr", &z)]);
    let open = || {
        engine
            .open(Location::Url("mem://zarr-replaced/a.zarr".into()))
            .unwrap()
    };
    let s = open();
    let corner = |s: &Slide| s.read(ReadRequest::at_level(0, 0, 0, 8, 8));
    let far = |s: &Slide| s.read(ReadRequest::at_level(0, 40, 40, 8, 8));
    corner(&s).unwrap();
    for (path, bytes) in other.files() {
        if path.ends_with("/0/c/0/0/0") {
            store.put(&path.replacen("s.zarr", "a.zarr", 1), bytes);
        }
    }
    assert_eq!(far(&s).unwrap_err().kind(), ErrorKind::Changed);
    let again = open();
    let px = far(&again).unwrap();
    assert_eq!(px.as_bytes()[..3], zarr_pixel(0, 40, 40).map(|v| !v));
}

/// Two slides of the same layout open on one engine, read at once by several threads: each gives
/// its own pixels, from memory and from a store, with the caches of the engine on.
#[rstest]
fn two_slides_of_one_engine_keep_their_pixels(
    #[values("files", "shards")] layout: &str,
    #[values(false, true)] from_store: bool,
) {
    let a = laid_out(Zarr::default(), layout);
    let b = Zarr {
        encode: |s, _, _, _| s.iter().map(|v| !v).collect(),
        ..a.clone()
    };
    let engine = Engine::builder().threads(4).build().unwrap();
    let open = |name: &str, z: &Zarr| {
        #[cfg(feature = "object-store")]
        if from_store {
            let store = crate::store::faulty::Faulty::new();
            for (path, bytes) in z.files() {
                store.put(&path, bytes);
            }
            let place = format!("mem://zarr-{name}");
            engine.remotes().with_client(&place, store).unwrap();
            let url = Location::Url(format!("{place}/{ZARR_DIR}"));
            return engine.open(url).unwrap();
        }
        // a build without stores reads both from memory
        let _ = (name, from_store);
        engine.open(memory(&z.files(), ZARR_DIR)).unwrap()
    };
    let (first, second) = (open("a", &a), open("b", &b));
    let whole = |s: &Slide| {
        let img = s.read(ReadRequest::at_level(0, 0, 0, 100, 70)).unwrap();
        img.as_bytes().to_vec()
    };
    let want: Vec<u8> = (0..7000)
        .flat_map(|i| zarr_pixel(0, i % 100, i / 100))
        .collect();
    let not: Vec<u8> = want.iter().map(|v| !v).collect();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..5 {
                    assert!(whole(&first) == want);
                    assert!(whole(&second) == not);
                }
            });
        }
    });
}

/// Each file is a request: a level of many files of less than 64 pixels on a side is refused, whatever
/// is stored of it, unless they are as wide or high as the level.
#[rstest]
#[case::one_pixel((256, 256), (1, 1), None, false)]
#[case::few_small((1024, 1024), (32, 32), None, true)]
#[case::one_too_many((1025, 1024), (32, 32), None, false)]
#[case::small_in_shards((1056, 1024), (32, 32), Some((2, 2)), true)]
#[case::small_shards((1056, 1024), (16, 16), Some((2, 2)), false)]
#[case::narrow((8192, 1024), (32, 64), None, false)]
#[case::low((1024, 8192), (64, 32), None, false)]
#[case::as_high_as_the_level((70_000, 40), (64, 40), None, true)]
#[case::large((16_384, 16_384), (256, 256), None, true)]
fn many_small_files_are_refused(
    #[case] level: (u32, u32),
    #[case] chunk: (u32, u32),
    #[case] shard: Option<(u32, u32)>,
    #[case] is_read: bool,
) {
    let z = Zarr {
        levels: vec![level],
        chunk,
        shard,
        is_missing: |_, _, _, _| true,
        ..Zarr::default()
    };
    // the documents: no chunk is stored
    let mut files = vec![(format!("{ZARR_DIR}/zarr.json"), z.group().into_bytes())];
    files.push((format!("{ZARR_DIR}/0/zarr.json"), z.array(0).into_bytes()));
    match open_files(&files) {
        Ok(_) => assert!(is_read, "opened"),
        Err(e) => {
            assert!(!is_read, "{e}");
            assert_eq!(e.kind(), ErrorKind::Unsupported);
            assert!(e.to_string().contains("64 pixels at least"), "{e}");
        }
    }
}

/// The requests of a read are bounded by its pixels: one for each file it covers, of 64 x 64 pixels
/// and one colour at the least; the image of one pixel a file is refused by its documents alone.
#[cfg(feature = "object-store")]
#[test]
fn a_read_opens_a_bounded_number_of_files() {
    let empty = |side: u32, chunk: (u32, u32)| Zarr {
        levels: vec![(side, side)],
        chunk,
        planes_apart: true,
        is_missing: |_, _, _, _| true,
        ..Zarr::default()
    };
    let (engine, store) = stored("zarr-many", &[("a.zarr", &empty(2048, (64, 64)))]);
    let tiny = empty(256, (1, 1));
    store.put("b.zarr/zarr.json", tiny.group().into_bytes());
    store.put("b.zarr/0/zarr.json", tiny.array(0).into_bytes());
    let requests = || store.all_gets() + store.heads();
    let open = |name: &str| engine.open(Location::Url(format!("mem://zarr-many/{name}")));

    let e = open("b.zarr").err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    assert!(requests() <= 6, "{} requests", requests());

    let s = open("a.zarr").unwrap();
    for (at, files) in [((0, 0), 4 * 4 * 3), ((800, 800), 5 * 5 * 3)] {
        let before = requests();
        s.read(ReadRequest::at_level(0, at.0, at.1, 256, 256))
            .unwrap();
        assert_eq!(requests() - before, files, "at {at:?}");
    }
}

/// An image of which no chunk is stored.
fn unstored(levels: &[(u32, u32)], chunk: (u32, u32)) -> Zarr {
    Zarr {
        levels: levels.to_vec(),
        chunk,
        is_missing: |_, _, _, _| true,
        ..Zarr::default()
    }
}

/// The error of a read of more files than one read may ask for.
fn assert_too_many_files(e: &Error, files: u64) {
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");
    let says = format!("a read of {files} files, more than the 65536 one read may ask for");
    assert!(e.to_string().contains(&says), "{e}");
}

/// The number of chunks of the plan of a window of level 0, as a read makes it: the refusal of a
/// window is there, and a window of many files is not read for the test.
fn planned(s: &Slide, rect: Rect) -> Result<usize> {
    let decoders = s.engine().core().decoders();
    let limits = Limits::default();
    let plan = plan::plan(
        &s.state().desc,
        SlideId(0),
        0,
        0,
        rect,
        0,
        decoders,
        &limits,
    )?;
    Ok(plan.steps.len())
}

/// The largest window of the default `read_bytes`, over files of 256 x 256 pixels it covers in
/// part, is within the limit of files of one read. It is read at a quarter of its size, in files of
/// 64 x 64 pixels, with the limit and the bands of the default settings a sixteenth of theirs: as
/// many files in as many bands.
#[rstest]
fn the_largest_window_of_files_of_256_pixels_is_read(#[values(false, true)] planes_apart: bool) {
    let z = Zarr {
        planes_apart,
        ..unstored(&[(40_000, 40_000)], (256, 256))
    };
    let s = open(&z).unwrap();
    let limits = Limits::default();
    let side = 18_918;
    let bytes = |side: u64| side * side * 3;
    assert!(bytes(side.into()) <= limits.read_bytes.as_bytes());
    assert!(bytes(u64::from(side) + 1) > limits.read_bytes.as_bytes());
    let steps = planned(&s, Rect::new(255, 255, side, side)).unwrap();
    assert_eq!(steps, 75 * 75);

    let z = Zarr {
        planes_apart,
        ..unstored(&[(10_000, 10_000)], (64, 64))
    };
    let tuning = Tuning::default();
    let engine = Engine::builder()
        .threads(2)
        .limits(Limits {
            read_bytes: ByteSize::bytes(limits.read_bytes.as_bytes() / 16),
            ..limits
        })
        .tuning(Tuning {
            band_bytes: tuning.band_bytes / 16,
            ..tuning
        })
        .build()
        .unwrap();
    let s = engine.open(memory(&z.files(), ZARR_DIR)).unwrap();
    let rect = Rect::new(63, 63, side / 4, side / 4);
    assert_eq!(planned(&s, rect).unwrap(), 75 * 75);
    s.read(ReadRequest::at_level(0, 63, 63, rect.w, rect.h))
        .unwrap();
}

/// A read asks for 65,536 files at most: those of chunks, one of each colour when they are apart,
/// or the shards. A window of exactly as many as that allows is planned, one of a file more is not
/// read.
#[rstest]
#[case::files(None, false, 64, 65_536, 65_537)]
#[case::shards(Some((2, 1)), false, 128, 65_536, 65_537)]
#[case::colours_apart(None, true, 64, 21_845, 65_538)]
fn one_read_asks_for_65536_files_at_most(
    #[case] shard: Option<(u32, u32)>,
    #[case] planes_apart: bool,
    #[case] across: u32,
    #[case] most: u32,
    #[case] refused: u64,
) {
    // files side by side in a row of one pixel
    let z = Zarr {
        shard,
        planes_apart,
        ..unstored(&[((most + 1) * across, 1)], (64, 1))
    };
    let s = open(&z).unwrap();
    let width = most * across;
    planned(&s, Rect::new(0, 0, width, 1)).unwrap();
    for (x, w) in [(0, width + 1), (1, width)] {
        let e = s.read(ReadRequest::at_level(0, x, 0, w, 1)).unwrap_err();
        assert_too_many_files(&e, refused);
    }
}

/// A slide with a pyramid reads as ever: its tiles, windows, thumbnail and Deep Zoom tiles.
#[cfg(feature = "deepzoom")]
#[rstest]
fn a_slide_with_a_pyramid_reads_as_ever(#[values(false, true)] composed: bool) {
    let z = Zarr {
        levels: vec![(1200, 900), (600, 450), (300, 225)],
        chunk: (256, 256),
        ..Zarr::default()
    };
    let s = open(&z).unwrap();
    check(&s, &z);
    for (level, &(w, h)) in z.levels.iter().enumerate() {
        for y in (0..h).step_by(256) {
            for x in (0..w).step_by(256) {
                let (x, y) = (i64::from(x), i64::from(y));
                s.read(ReadRequest::at_level(level, x, y, 256, 256))
                    .unwrap();
            }
        }
    }
    let options = DeepZoomOptions::default().with_composed_levels(composed);
    let dz = DeepZoom::new(&s, options).unwrap();
    let small = dz.thumbnail(128, 128).unwrap();
    assert_eq!((small.width(), small.height()), (128, 96));
    for (level, &(cols, rows)) in dz.level_tiles().iter().enumerate() {
        for row in 0..rows {
            for col in 0..cols {
                dz.tile(level, col, row).unwrap();
            }
        }
    }
}

/// A large smallest level still gives its thumbnail: here one of 65,536
/// files, under a level of 458,752. Levels of one row have a downsample of the mean of 7 and 1.
#[cfg(feature = "deepzoom")]
#[rstest]
fn a_large_smallest_level_gives_its_thumbnail(#[values(false, true)] composed: bool) {
    let smallest = 64 * 65_536;
    let z = unstored(&[(7 * smallest, 1), (smallest, 1)], (64, 1));
    let s = open(&z).unwrap();
    let options = DeepZoomOptions::default().with_composed_levels(composed);
    let dz = DeepZoom::new(&s, options).unwrap();
    dz.thumbnail(2048, 2048).unwrap();
}

/// The blocks of composed levels are read one by one, each of few files: what is asked of them all
/// is counted as one read.
#[cfg(feature = "deepzoom")]
#[test]
fn a_composed_read_is_counted_whole() {
    let z = unstored(&[(64 * 65_536 + 1, 1)], (64, 1));
    let s = open(&z).unwrap();
    let options = DeepZoomOptions::default().with_composed_levels(true);
    let dz = DeepZoom::new(&s, options).unwrap();
    for got in [dz.thumbnail(64, 64), dz.tile(0, 0, 0)] {
        assert_too_many_files(&got.unwrap_err(), 65_537);
    }
    // a tile of the finest composed level covers few files
    let finest = (0..dz.level_count()).rfind(|&level| dz.composed(level));
    dz.tile(finest.unwrap(), 0, 0).unwrap();
}

/// A refused read asks the storage for nothing: a window, a thumbnail or a Deep Zoom tile,
/// with composed levels or without, blocking or not.
#[cfg(all(feature = "object-store", feature = "deepzoom"))]
#[test]
fn a_refused_read_sends_no_request() {
    // 257 x 257 files
    let z = unstored(&[(16_448, 16_448)], (64, 64));
    let (engine, store) = stored("zarr-over", &[("a.zarr", &z)]);
    let s = engine
        .open(Location::Url("mem://zarr-over/a.zarr".into()))
        .unwrap();
    let requests = || store.all_gets() + store.heads();
    let opened = requests();
    let whole = ReadRequest::at_level(0, 0, 0, 16_448, 16_448);
    let mut refused = vec![s.read(whole).err(), block_on(s.read_async(whole)).err()];
    for composed in [false, true] {
        let options = DeepZoomOptions::default().with_composed_levels(composed);
        let dz = DeepZoom::new(&s, options).unwrap();
        refused.extend([
            dz.thumbnail(64, 64).err(),
            block_on(dz.thumbnail_async(64, 64)).err(),
            dz.tile(0, 0, 0).err(),
            block_on(dz.tile_async(0, 0, 0)).err(),
        ]);
    }
    for e in refused {
        assert_too_many_files(&e.unwrap(), 66_049);
    }
    assert_eq!(requests(), opened);
}

/// A scan of shards in a store: the windows that come next are fetched and decoded before their reads,
/// with the right pixels, and nothing is fetched twice.
#[cfg(feature = "object-store")]
#[test]
fn a_scan_of_shards_is_read_ahead() {
    use crate::store::faulty::{Fault, Faulty, counted, engine_over};
    use lamelle_testkit::faults::wait_for;

    /// Windows down a column: their rows are far apart in a shard, whose own readahead brings few.
    const ROWS: u32 = 16;
    const WINDOW: u32 = 256;
    const BLOCK: u64 = 64 << 10;
    let z = Zarr {
        levels: vec![(2048, ROWS * WINDOW)],
        chunk: (64, 64),
        shard: Some((32, 32)),
        ..Zarr::default()
    };
    let store = Faulty::new();
    let mut blocks = 0;
    for (path, bytes) in z.files() {
        blocks += (bytes.len() as u64).div_ceil(BLOCK);
        store.put(&path, bytes);
    }
    store.sticky(Some(Fault::Slow(std::time::Duration::from_millis(3))));
    let opts = counted().max_block_bytes(ByteSize::kib(64));
    let engine = engine_over("zarr-scan", store.clone(), opts);
    let s = engine
        .open(Location::Url(format!("mem://zarr-scan/{ZARR_DIR}")))
        .unwrap();
    let read = |n: u32| {
        let (x, y) = (n / ROWS * WINDOW, n % ROWS * WINDOW);
        let at = (i64::from(x), i64::from(y));
        let img = s
            .read(ReadRequest::at_level(0, at.0, at.1, WINDOW, WINDOW))
            .unwrap();
        for (i, px) in (0u32..).zip(img.as_bytes().as_chunks::<3>().0) {
            let (x, y) = (x + i % WINDOW, y + i / WINDOW);
            assert_eq!(*px, zarr_pixel(0, x, y), "pixel ({x}, {y})");
        }
    };
    let (first, all) = (40, 2048 / WINDOW * ROWS);
    (0..first).for_each(read);
    let chunks = u64::from(first) * 16;
    wait_for(std::time::Duration::from_secs(20), "windows ahead", || {
        engine.stats().tiles.entries > chunks
    });
    (first..all).for_each(read);
    // beside the blocks: the listing's documents, and the index of each shard
    let gets = store.all_gets();
    assert!(gets <= blocks + 12, "{gets} requests for {blocks} blocks");
}

/// The bytes of a shard that a slide is told it will need are fetched at once: the read of them then
/// sends no request.
#[cfg(feature = "object-store")]
#[test]
fn bytes_announced_are_fetched_before_their_read() {
    use crate::core::io::Advice;
    use crate::store::faulty::{Faulty, counted, engine_over};
    use lamelle_testkit::faults::wait_for;

    use super::files::data_at;

    let z = Zarr {
        levels: vec![(1024, 1024)],
        chunk: (64, 64),
        shard: Some((16, 16)),
        ..Zarr::default()
    };
    let store = Faulty::new();
    for (path, bytes) in z.files() {
        store.put(&path, bytes);
    }
    let opts = counted().max_block_bytes(ByteSize::kib(64));
    let engine = engine_over("zarr-prefetch", store.clone(), opts);
    let s = engine
        .open(Location::Url(format!("mem://zarr-prefetch/{ZARR_DIR}")))
        .unwrap();
    // the shard is open, and its index known
    s.read(ReadRequest::at_level(0, 0, 0, 64, 64)).unwrap();
    let before = store.all_gets();
    // the 64 x 64 chunk of column 8 and row 8, in a shard of 16 across, not packed
    let chunk = 64 * 64 * 3;
    let at = (8 * 16 + 8) * chunk;
    let blob = &s.state().desc.blobs[0];
    blob.advise(Advice::WillNeed(vec![data_at(0, &(at..at + chunk))]));
    wait_for(std::time::Duration::from_secs(20), "the bytes", || {
        store.all_gets() > before && store.flying() == 0
    });
    let sent = store.all_gets();
    let img = s.read(ReadRequest::at_level(0, 512, 512, 64, 64)).unwrap();
    assert_eq!(img.as_bytes()[..3], zarr_pixel(0, 512, 512));
    assert_eq!(store.all_gets(), sent);
}

/// The record of a shard that is not there takes as much as its index: all of them share one.
#[test]
fn missing_shards_share_their_record() {
    use super::{files::record_at, level::ShardIndex};
    use crate::core::{io::Access, task::block_on};

    let z = Zarr {
        levels: vec![(2048, 2048)],
        chunk: (2, 2),
        shard: Some((512, 512)),
        is_missing: |_, _, _, _| true,
        ..Zarr::default()
    };
    let files = vec![
        (format!("{ZARR_DIR}/zarr.json"), z.group().into_bytes()),
        (format!("{ZARR_DIR}/0/zarr.json"), z.array(0).into_bytes()),
    ];
    let s = open_files(&files).unwrap();
    let index = ShardIndex {
        entries: 512 * 512,
        at_start: false,
        has_checksum: true,
    };
    let ranges = [0, 3].map(|n| record_at(n, Some(&index)));
    let blob = &s.state().desc.blobs[0];
    let got = block_on(blob.get(&ranges, Access::Metadata)).unwrap();
    assert_eq!(got[0].len(), 8 + 512 * 512 * 16);
    assert!(got[0].iter().all(|&b| b == 0));
    assert_eq!(got[0].as_ptr(), got[1].as_ptr());
}

/// The levels of an image have one value for what is not stored, and an array is not an image.
#[test]
fn other_images_are_refused_by_what_they_are() {
    let mut files = Zarr::default().files();
    for (path, bytes) in &mut files {
        if path.ends_with("/1/zarr.json") {
            let text = String::from_utf8(std::mem::take(bytes)).unwrap();
            *bytes = text
                .replace(r#""fill_value":0"#, r#""fill_value":255"#)
                .into();
        }
    }
    let e = open_files(&files).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    assert!(e.to_string().contains("different fill values"), "{e}");

    let array = memory(&Zarr::default().files(), "s.zarr/0");
    let e = engine().open(array).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    assert!(e.to_string().contains("an array on its own"), "{e}");
}

/// Files beside the `zarr.json` do not make the image another slide, unless they are of DICOM: a
/// directory that holds a series is that series.
#[rstest]
fn a_directory_of_dicom_files_is_a_series(
    #[values("zarr.json", ".zattrs", ".zgroup", ".zarray")] stray: &str,
    #[values(["1.dcm", "2.dcm"], ["1.2.840.10008.5.1", "2"])] names: [&str; 2],
) {
    use lamelle_testkit::dicom::{Dcm, RLE};

    let mut files: Files = vec![
        (format!("d/{stray}"), Zarr::default().group().into_bytes()),
        ("d/0.txt".into(), b"notes".to_vec()),
    ];
    files.push((format!("d/{}", names[1]), b"no DICOM file".to_vec()));
    files.push((format!("d/{}", names[0]), Dcm::new(RLE).bytes()));
    let s = engine().open(memory(&files, "d")).unwrap();
    assert_eq!(s.info().container, Container::Dicom);

    let mut image = Zarr::default().files();
    image.push((format!("{ZARR_DIR}/README.txt"), b"notes".to_vec()));
    image.push((format!("{ZARR_DIR}/x.dcm"), vec![0; 200]));
    check(&open_files(&image).unwrap(), &Zarr::default());
}

/// An array opened by its own directory, or an image of version 2, is refused before the chunks beside
/// its document are looked at, however many they are.
#[cfg(feature = "object-store")]
#[rstest]
fn an_array_is_refused_before_its_chunks_are_opened(
    #[values(("zarr.json", "an array on its own"), (".zarray", "version 2 of Zarr"))] document: (
        &str,
        &str,
    ),
    #[values("", "c.")] prefix: &str,
) {
    use crate::store::faulty::{Faulty, counted, engine_over};

    let (document, why) = document;
    let store = Faulty::new();
    store.put(
        &format!("a/{document}"),
        Zarr::default().array(0).into_bytes(),
    );
    for n in 0..300 {
        store.put(&format!("a/{prefix}{}.{}.0", n / 20, n % 20), vec![0; 200]);
    }
    let engine = engine_over("zarr-array", store.clone(), counted());
    let e = engine
        .open(Location::Url("mem://zarr-array/a".into()))
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    assert!(e.to_string().contains(why), "{e}");
    let requests = store.all_gets() + store.heads();
    assert!(requests <= 4, "{requests} requests");
}

/// A series beside a `zarr.json` costs no more requests than beside any other file.
#[cfg(feature = "object-store")]
#[test]
fn telling_a_series_from_an_image_is_no_request() {
    use crate::store::faulty::{Faulty, counted, engine_over};
    use lamelle_testkit::dicom::{Dcm, RLE};

    let requests = |stray: &str| {
        let store = Faulty::new();
        store.put(&format!("d/{stray}"), b"{}".to_vec());
        store.put("d/1.dcm", Dcm::new(RLE).bytes());
        let engine = engine_over("dicom-stray", store.clone(), counted());
        let s = engine
            .open(Location::Url("mem://dicom-stray/d".into()))
            .unwrap();
        assert_eq!(s.info().container, Container::Dicom);
        store.all_gets() + store.heads()
    };
    let of_any = requests("notes.txt");
    for stray in ["zarr.json", ".zattrs"] {
        assert_eq!(requests(stray), of_any, "{stray}");
    }
}

/// Many threads read a slide of many more files than are kept open: right pixels, and a bounded
/// number of descriptors.
#[test]
fn many_threads_share_the_files_kept_open() {
    let z = Zarr {
        levels: vec![(64, 64)],
        chunk: (2, 2),
        ..Zarr::default()
    };
    let dir = TempDir::new("zarr-threads");
    write(&z.files(), &dir);
    let engine = Engine::builder().threads(4).tile_cache(0).build().unwrap();
    let s = engine.open(dir.0.join(ZARR_DIR).as_path()).unwrap();
    // of this slide only: other tests may run in this process
    #[cfg(target_os = "linux")]
    let descriptors = || {
        let Ok(all) = std::fs::read_dir("/proc/self/fd") else {
            return 0;
        };
        all.flatten()
            .filter_map(|e| std::fs::read_link(e.path()).ok())
            .filter(|p| p.starts_with(&dir.0))
            .count()
    };
    #[cfg(not(target_os = "linux"))]
    let descriptors = || 0;
    let most = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(|| {
                for _ in 0..3 {
                    check(&s, &z);
                    most.fetch_max(descriptors(), std::sync::atomic::Ordering::Relaxed);
                }
            });
        }
    });
    // 32 kept, and about two for each of the 16 readers and the 4 threads: 1,024 files in all
    let most = most.into_inner();
    assert!(most <= 32 + 2 * (16 + 4), "{most} files open");
}

/// Chunks that are not stored are of the fill value: a file, a chunk of a shard, a shard, one
/// colour of a chunk.
#[rstest]
fn missing_chunks_are_of_the_fill_value(
    #[values("files", "shards", "colours first", "planes", "planes in shards")] layout: &str,
    #[values(0, 255, 40)] fill: u8,
    #[values("bytes", "zstd")] codec: &str,
) {
    let z = Zarr {
        fill,
        is_missing: |level, x, y, c| level == 0 && (x + y + c) % 2 == 0 || level == 1 && x == 1,
        ..laid_out(of_bytes(codec), layout)
    };
    check(&open(&z).unwrap(), &z);
}

/// A level with no chunk at all; its pixels are transparent where the format has an alpha.
#[test]
fn an_empty_level_reads_as_background() {
    let z = Zarr {
        is_missing: |level, _, _, _| level == 0,
        fill: 9,
        ..Zarr::default()
    };
    let s = open(&z).unwrap();
    check(&s, &z);
    let req = ReadRequest::at_level(0, 0, 0, 4, 4).with_format(PixelFormat::Rgba8);
    assert!(s.read(req).unwrap().as_bytes().iter().all(|&v| v == 0));
}

/// A codec under a name of the caller's; without it, the error names the codec.
#[test]
fn a_codec_under_a_name_of_the_callers() {
    let z = Zarr {
        shard: Some((2, 2)),
        ..packed(r#"{"name":"example.webp","configuration":{"a":1}}"#, webp)
    };
    let e = open(&z).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    let says = e.to_string();
    assert!(
        says.starts_with(r#"Zarr: unsupported codec "example.webp"; if it is another name"#),
        "{says}"
    );
    for how in ["`zarr_codec`", "`zarr_codecs`", "`zarrCodecs`"] {
        assert!(says.contains(how), "{says}");
    }
    // a name that cannot be mapped: no way out to give
    let blosc = refusal(
        &Zarr::default(),
        r#"{"name":"bytes"}"#,
        r#""bytes","blosc""#,
    );
    assert_eq!(blosc.to_string(), r#"Zarr: unsupported codec "blosc""#);
    let engine = Engine::builder()
        .threads(2)
        .zarr_codec("example.webp", ZarrCodec::Webp)
        .zarr_codec("example.zstd", "zstd".parse().unwrap())
        .build()
        .unwrap();
    let s = engine.open(memory(&z.files(), ZARR_DIR)).unwrap();
    check(&s, &z);
    assert!("example".parse::<ZarrCodec>().is_err());
}

/// What a writer of whole slides makes under names of its own: every level down to one pixel, the
/// smallest in one chunk with its edges, chunks and shards of nothing left out, and members of the
/// metadata that lamelle has no use for.
#[rstest]
#[case::jpeg("jpeg", r#"{"name":"example.jpeg","configuration":{"quality":90}}"#)]
#[case::jpeg_of_no_configuration("jpeg", r#"{"name":"example.jpeg"}"#)]
#[case::webp("webp", r#"{"name":"example.webp","configuration":{}}"#)]
#[case::webp_by_its_name_alone("webp", r#""example.webp""#)]
#[case::png("png", r#"{"name":"example.png","configuration":{"level":6}}"#)]
#[case::zstd(
    "zstd",
    r#"{"name":"bytes"},{"name":"zstd","configuration":{"level":3,"checksum":false}}"#
)]
fn reads_a_whole_pyramid_under_names_of_the_callers(#[case] codec: &str, #[case] codecs: &str) {
    let encode: lamelle_testkit::zarr::Encode = match codec {
        "jpeg" => |_, _, _, _| jpeg_tile(),
        "webp" => webp,
        "png" => png,
        _ => |samples, _, _, _| zstd(samples),
    };
    let mut levels = vec![(33_000, 100)];
    while let Some(&(w, h)) = levels.last()
        && (w, h) != (1, 1)
    {
        levels.push((u32::div_ceil(w, 2), u32::div_ceil(h, 2)));
    }
    assert_eq!(levels.len(), 17);
    let z = Zarr {
        levels,
        chunk: (64, 64),
        shard: Some((3, 3)),
        is_missing: |level, x, y, _| level < 4 && (x % 16 != 1 || y == 1 && x == 17),
        attributes: r#""_creator":{"name":"example","version":"1.2"},"example":{"vendor":"A","scanner":null,"mpp_max":0.25},"#.into(),
        fields: r#","attributes":{"_zarrs":{"description":"made by zarrs","version":"0.24.0"}},"dimension_names":["y","x","c"]"#.into(),
        ..packed(codecs, encode)
    };
    let mut names = Engine::builder().threads(2);
    for of in [ZarrCodec::Jpeg, ZarrCodec::Webp, ZarrCodec::Png] {
        names = names.zarr_codec(format!("example.{of}"), of);
    }
    let s = names
        .build()
        .unwrap()
        .open(memory(&z.files(), ZARR_DIR))
        .unwrap();
    if codec == "jpeg" {
        let tile = lamelle_jpeg_pixels(&jpeg_tile());
        let tile = tile.as_chunks::<3>().0;
        check_pixels(&s, &z, |_, x, y| tile[(y % 64 * 64 + x % 64) as usize]);
    } else {
        check(&s, &z);
    }
    assert_eq!(s.info().mpp, Some((0.25, 0.25)));
    let p = s.properties();
    assert_eq!(p.get("zarr._creator.name").unwrap(), "example");
    assert_eq!(p.get("zarr.example.mpp_max").unwrap(), "0.25");
    assert!(!p.contains_key("zarr.example.scanner"));
    #[cfg(feature = "deepzoom")]
    {
        let thumbnail = s.thumbnail(256, 256).unwrap();
        assert_eq!((thumbnail.width(), thumbnail.height()), (256, 1));
    }
}

/// A name of the caller's says how a chunk is decoded, not that it is right: the image must be of
/// the format, the size and the colours of its chunk.
#[rstest]
#[case::another_format(|_: &[u8], _: u32, _: u32, _: u32| jpeg_tile())]
#[case::another_size(|s: &[u8], w: u32, h: u32, _: u32| webp(&s[..(w * (h - 1) * 3) as usize], w, h - 1, 3))]
#[case::no_image(|s: &[u8], _: u32, _: u32, _: u32| s.to_vec())]
fn chunks_under_names_of_the_callers_are_checked(#[case] encode: lamelle_testkit::zarr::Encode) {
    let z = Zarr {
        levels: vec![(64, 64)],
        chunk: (64, 64),
        ..packed(r#""example.webp""#, encode)
    };
    let engine = Engine::builder()
        .threads(1)
        .zarr_codec("example.webp", ZarrCodec::Webp)
        .build()
        .unwrap();
    let s = engine.open(memory(&z.files(), ZARR_DIR)).unwrap();
    let e = s.read(ReadRequest::at_level(0, 0, 0, 64, 64)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
}

/// A name that has a meaning keeps it, and an empty one is none.
#[rstest]
fn a_known_codec_takes_no_other_meaning(
    #[values(
        "",
        "webp",
        "zstd",
        "crc32c",
        "imagecodecs_png",
        "bytes",
        "transpose",
        "sharding_indexed",
        "blosc"
    )]
    name: &str,
) {
    let e = Engine::builder()
        .zarr_codec("example.webp", ZarrCodec::Webp)
        .zarr_codec(name, ZarrCodec::Webp)
        .build()
        .err()
        .unwrap();
    assert_eq!(e.kind(), ErrorKind::Caller);
    let says = match name {
        "" => "a Zarr codec of an empty name".to_string(),
        name => format!("the Zarr codec {name:?} already has a meaning"),
    };
    assert!(e.to_string().contains(&says), "{e}");
}

/// What is not read is refused by its name.
#[rstest]
#[case::blosc(
    r#"{"name":"bytes"}"#,
    r#"{"name":"bytes"},{"name":"blosc"}"#,
    r#"codec "blosc""#
)]
#[case::sixteen_bits(r#""uint8""#, r#""uint16""#, r#"samples of type "uint16""#)]
#[case::named_type(r#""uint8""#, r#"{"name":"struct"}"#, r#"samples of type "struct""#)]
#[case::four_colours("70,100,3]", "70,100,4]", "an image of 3 colours")]
#[case::other_grid(r#""regular""#, r#""rectilinear""#, "a chunk grid of type")]
#[case::other_keys(r#""name":"default""#, r#""name":"flat""#, "chunk keys of type")]
#[case::version_2(r#""zarr_format":3"#, r#""zarr_format":2"#, "version 2 of Zarr")]
#[case::later_ome(
    r#""version":"0.5""#,
    r#""version":"0.7""#,
    r#"version "0.7" of OME-Zarr"#
)]
#[case::earlier_ome(r#""ome":{"#, r#""multiscales":[],"other":{"#, "before 0.5")]
#[case::plate(r#""multiscales""#, r#""plate""#, "a plate")]
#[case::no_image(r#""multiscales""#, r#""labels""#, "a group without an image")]
#[case::other_axis(
    r#""name":"c","type":"channel""#,
    r#""name":"q","type":"phase""#,
    r#"the axis "q""#
)]
#[case::no_colours(
    r#""name":"c","type":"channel""#,
    r#""name":"t","type":"time""#,
    "without the axes"
)]
#[case::transformers(
    r#""codecs":"#,
    r#""storage_transformers":[{}],"codecs":"#,
    "storage transformers"
)]
#[case::columns_first(
    BYTES,
    r#"{"name":"transpose","configuration":{"order":[1,0,2]}},"bytes""#,
    "dimensions"
)]
#[case::mixed(
    BYTES,
    r#"{"name":"transpose","configuration":{"order":[0,2,1]}},"bytes""#,
    "dimensions"
)]
#[case::planar_image(
    BYTES,
    r#"{"name":"transpose","configuration":{"order":[2,0,1]}},"png""#,
    "image chunks"
)]
#[case::jpeg_of_ycbcr(
    BYTES,
    r#"{"name":"jpeg","configuration":{"encoded_color_space":"ycbcr","decoded_color_space":"ycbcr"}}"#,
    "not RGB"
)]
#[case::imagecodecs_jpeg_of_ycbcr(
    BYTES,
    r#"{"name":"imagecodecs_jpeg","configuration":{"colorspace_data":"YCBCR"}}"#,
    "not RGB"
)]
#[case::jpeg_without_tables(
    BYTES,
    r#"{"name":"imagecodecs_jpeg","configuration":{"tables":"AA=="}}"#,
    "without their tables"
)]
#[case::nested(BYTES, r#"{"name":"sharding_indexed","configuration":{"chunk_shape":[16,16,3],"codecs":[{"name":"sharding_indexed"}],"index_codecs":["bytes"]}}"#, "")]
fn unsupported_images_are_named(#[case] from: &str, #[case] to: &str, #[case] says: &str) {
    let e = refusal(&Zarr::default(), from, to);
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");
    assert!(e.to_string().starts_with("Zarr: unsupported "), "{e}");
    assert!(e.to_string().contains(says), "{e}");
}

/// The same of shards.
#[rstest]
#[case::in_shards(
    r#""codecs":[{"name":"bytes"}]"#,
    r#""codecs":["sharding_indexed"]"#,
    "shards in shards"
)]
#[case::packed_index(r#"{"name":"crc32c"}"#, r#"{"name":"zstd"}"#, r#"codec "zstd""#)]
#[case::big_endian(r#""little""#, r#""big""#, "little-endian")]
#[case::packed_shards(
    r#""codecs":[{"name":"sharding"#,
    r#""codecs":["crc32c",{"name":"sharding"#,
    "behind another codec"
)]
fn unsupported_shards_are_named(#[case] from: &str, #[case] to: &str, #[case] says: &str) {
    let z = laid_out(Zarr::default(), "shards");
    let e = refusal(&z, from, to);
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");
    assert!(e.to_string().contains(says), "{e}");
}

/// The dimensions of the array in any order, its samples in the two orders that are read: chunks in
/// files and in shards, whose index follows the order of the array.
#[rstest]
fn reads_every_order_of_the_dimensions(
    #[values("yxc", "cyx", "ycx", "xyc", "xcy", "cxy")] axes: &'static str,
    #[values("yxc", "cyx")] stored: &'static str,
    #[values(false, true)] planes_apart: bool,
    #[values("files", "shards", "index first")] layout: &str,
) {
    let z = Zarr {
        axes,
        stored: Some(stored),
        planes_apart,
        ..laid_out(Zarr::default(), layout)
    };
    check(&open(&z).unwrap(), &z);
}

/// The same of one colour a chunk whose samples are as in the array, and of images.
#[rstest]
#[case::planes("ycx", None, true, BYTES, |s: &[u8], _: u32, _: u32, _: u32| s.to_vec())]
#[case::images("xyc", Some("yxc"), false, r#"{"name":"png"}"#, png)]
#[case::images_of_planes("cxy", Some("cyx"), true, r#"{"name":"png"}"#, png)]
fn reads_shards_of_other_orders(
    #[case] axes: &'static str,
    #[case] stored: Option<&'static str>,
    #[case] planes_apart: bool,
    #[case] codecs: &str,
    #[case] encode: lamelle_testkit::zarr::Encode,
) {
    let z = Zarr {
        axes,
        stored,
        planes_apart,
        shard: Some((3, 2)),
        ..packed(codecs, encode)
    };
    check(&open(&z).unwrap(), &z);
}

/// Eight codecs are read, and no more: not those of the chunks, of the array or of the index.
#[test]
fn long_lists_of_codecs_are_refused() {
    let checked = |n: usize| {
        let codecs = [r#""bytes""#.to_string(), vec![r#""crc32c""#; n].join(",")].join(",");
        Zarr {
            codecs,
            ..Zarr::default()
        }
    };
    let seven = Zarr {
        encode: |s, _, _, _| (0..7).fold(s.to_vec(), |data, _| with_crc32c(data)),
        ..checked(7)
    };
    check(&open(&seven).unwrap(), &seven);
    for z in [checked(8), checked(100_000)] {
        let sharded = laid_out(z.clone(), "shards");
        for z in [z, sharded] {
            let e = open(&z).err().unwrap();
            assert_eq!(e.kind(), ErrorKind::BadInput);
            assert!(e.to_string().contains("more than 8"), "{e}");
        }
    }
    let crc = r#"{"name":"crc32c"}"#;
    let e = refusal(
        &laid_out(Zarr::default(), "shards"),
        crc,
        &[crc; 9].join(","),
    );
    assert!(e.to_string().contains("index_codecs"), "{e}");
}

/// A field the specification does not have is refused, unless it says that it may be ignored.
#[rstest]
#[case::group(r#""node_type":"group","#)]
#[case::array(r#""node_type":"array","#)]
fn unknown_fields_are_refused(#[case] after: &str) {
    let with = |field: &str| {
        let z = Zarr::default();
        let mut files = z.files();
        for (_, bytes) in files.iter_mut().filter(|f| f.0.ends_with("zarr.json")) {
            let text = String::from_utf8(std::mem::take(bytes)).unwrap();
            *bytes = text
                .replace(after, &format!("{after}{field},"))
                .into_bytes();
        }
        open_files(&files)
    };
    for field in [
        r#""later":1"#,
        r#""later":null"#,
        r#""later":{"name":"a"}"#,
        r#""later":{"must_understand":true}"#,
    ] {
        let e = with(field).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Unsupported, "{field}");
        assert!(e.to_string().contains(r#"the field "later""#), "{e}");
    }
    let s = with(r#""later":{"must_understand":false,"a":[1]}"#).unwrap();
    check(&s, &Zarr::default());
}

/// What zarr-python writes beside the fields every document has.
#[test]
fn the_other_fields_of_the_specification_are_read() {
    let z = Zarr::default();
    let mut files = z.files();
    for (path, bytes) in files.iter_mut().filter(|f| f.0.ends_with("zarr.json")) {
        let text = String::from_utf8(std::mem::take(bytes)).unwrap();
        let more = if path.as_str() == "s.zarr/zarr.json" {
            r#""consolidated_metadata":{"kind":"inline","must_understand":false,"metadata":{}},"#
        } else {
            r#""attributes":{"a":1},"storage_transformers":[],"dimension_names":["y","x",null],"#
        };
        *bytes = text.replacen('{', &format!("{{{more}"), 1).into_bytes();
    }
    // the group's own attributes are still those of the image
    check(&open_files(&files).unwrap(), &z);
}

/// Metadata that says what cannot be: an error, no panic and no large allocation.
#[rstest]
#[case::not_json("{", "[")]
#[case::huge_sides("70,100,3]", "4611686018427387904,4611686018427387904,3]")]
#[case::no_rows("70,100,3]", "0,100,3]")]
#[case::negative("70,100,3]", "-1,100,3]")]
#[case::more_dimensions("70,100,3]", "70,100,3,1]")]
#[case::fewer_dimensions("70,100,3]", "100,3]")]
#[case::empty_chunks("32,32,3]", "0,32,3]")]
#[case::tiny_chunks("70,100,3]", "2000000000,2000000000,3]")]
#[case::huge_chunks("32,32,3]", "18446744073709551615,32,3]")]
#[case::whole_level_chunks("32,32,3]", "2147483648,2147483648,3]")]
#[case::fill(r#""fill_value":0"#, r#""fill_value":256"#)]
#[case::no_fill(r#""fill_value":0,"#, "")]
#[case::no_bytes(BYTES, "")]
#[case::bytes_late(BYTES, r#"{"name":"zstd"},"bytes""#)]
#[case::bytes_twice(BYTES, r#""bytes","bytes""#)]
#[case::image_late(BYTES, r#""bytes","png""#)]
#[case::bad_transpose(
    BYTES,
    r#"{"name":"transpose","configuration":{"order":[0,0,9]}},"bytes""#
)]
#[case::no_name(BYTES, "3")]
#[case::outside(r#""path":"0""#, r#""path":"../s.zarr/0""#)]
#[case::absolute(r#""path":"0""#, r#""path":"/0""#)]
#[case::no_level(r#""path":"0""#, r#""path":"7""#)]
#[case::a_group_as_level(r#""path":"0""#, r#""path":"""#)]
#[case::no_levels(r#""datasets":["#, r#""datasets":[],"d":["#)]
#[case::one_path_twice(r#""path":"1""#, r#""path":"0/""#)]
#[case::jpeg_of_grey(
    BYTES,
    r#"{"name":"jpeg","configuration":{"encoded_color_space":"grayscale"}}"#
)]
#[case::no_axis_twice(r#""name":"x""#, r#""name":"y""#)]
fn impossible_metadata_is_refused(#[case] from: &str, #[case] to: &str) {
    let e = refusal(&Zarr::default(), from, to);
    assert!(
        matches!(e.kind(), ErrorKind::BadInput | ErrorKind::Unsupported),
        "{e}"
    );
}

#[test]
fn long_documents_and_many_levels_are_refused() {
    let mut files = Zarr::default().files();
    files[0].1.resize(5 << 20, b' ');
    let e = open_files(&files).err().unwrap();
    assert!(matches!(e, Error::LimitExceeded { .. }), "{e}");

    let many = Zarr {
        levels: vec![(1, 1); 65],
        ..Zarr::default()
    };
    assert_eq!(open(&many).err().unwrap().kind(), ErrorKind::BadInput);

    let growing = Zarr {
        levels: vec![(50, 35), (100, 70)],
        ..Zarr::default()
    };
    assert_eq!(open(&growing).err().unwrap().kind(), ErrorKind::BadInput);
}

/// The image of version 2 is refused as such, by its directory and by its documents.
#[rstest]
fn version_2_is_named(#[values("", "/.zgroup")] by: &str) {
    let files = vec![
        ("s.zarr/.zgroup".to_string(), br#"{"zarr_format":2}"#.into()),
        ("s.zarr/.zattrs".to_string(), b"{}".into()),
    ];
    let e = engine()
        .open(memory(&files, &format!("s.zarr{by}")))
        .err()
        .unwrap();
    assert!(e.to_string().contains("version 2 of Zarr"), "{e}");
}

/// A shard of level 0 with its index changed by `edit`, given the entries and the whole index.
fn with_index(edit: impl Fn(&mut Vec<u8>)) -> Result<Vec<u8>> {
    let z = Zarr {
        levels: vec![(64, 64)],
        shard: Some((2, 2)),
        index_checksum: false,
        ..Zarr::default()
    };
    let mut files = z.files();
    let shard = &mut files
        .iter_mut()
        .find(|f| f.0.ends_with("/c/0/0/0"))
        .unwrap()
        .1;
    let mut index = shard.split_off(shard.len() - 64);
    edit(&mut index);
    shard.extend(index);
    let s = open_files(&files)?;
    s.read(ReadRequest::at_level(0, 0, 0, 64, 64))
        .map(|i| i.as_bytes().to_vec())
}

/// The index of a shard that points past it, at nothing or at part of a chunk, or that is cut.
#[rstest]
#[case::past_the_end(|i: &mut Vec<u8>| i[..8].copy_from_slice(&(1u64 << 40).to_le_bytes()))]
#[case::overflowing(|i: &mut Vec<u8>| i[..8].copy_from_slice(&(u64::MAX - 1).to_le_bytes()))]
#[case::huge_length(|i: &mut Vec<u8>| i[8..16].copy_from_slice(&(u64::MAX - 5).to_le_bytes()))]
#[case::no_length(|i: &mut Vec<u8>| i[8..16].fill(0))]
#[case::short(|i: &mut Vec<u8>| i[8..16].copy_from_slice(&5u64.to_le_bytes()))]
#[case::half_missing(|i: &mut Vec<u8>| i[..8].fill(0xff))]
#[case::cut(|i: &mut Vec<u8>| i.truncate(9))]
fn damaged_indexes_are_errors(#[case] edit: fn(&mut Vec<u8>)) {
    let e = with_index(edit).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
}

/// Two chunks of a shard may be the same bytes.
#[test]
fn chunks_may_share_their_bytes() {
    let px = with_index(|i| i.copy_within(..16, 16)).unwrap();
    let rows = px.as_chunks::<{ 64 * 3 }>().0;
    assert!(rows[..32].iter().all(|r| r[..96] == r[96..]));
}

/// A shard shorter than its index, and one whose checksum is not its own.
#[test]
fn damaged_shards_are_errors() {
    let z = laid_out(Zarr::default(), "shards");
    let read = |edit: &dyn Fn(&mut Vec<u8>)| {
        let mut files = z.files();
        edit(
            &mut files
                .iter_mut()
                .find(|f| f.0.ends_with("/c/0/0/0"))
                .unwrap()
                .1,
        );
        let s = open_files(&files).unwrap();
        s.read(ReadRequest::at_level(0, 0, 0, 100, 70)).unwrap_err()
    };
    let e = read(&|f| f.truncate(50));
    assert!(e.to_string().contains("whose index takes 100"), "{e}");
    let e = read(&|f| {
        let at = f.len() - 7;
        f[at] ^= 1;
    });
    assert!(e.to_string().contains("CRC-32C"), "{e}");
}

/// Chunks that hold more or less than their samples: refused with no more memory than theirs.
#[rstest]
#[case::plain(BYTES, |s: &[u8], _: u32, _: u32, _: u32| s[1..].to_vec())]
#[case::zstd_short(r#""bytes","zstd""#, |s: &[u8], _: u32, _: u32, _: u32| zstd(&s[1..]))]
#[case::zstd_long(r#""bytes","zstd""#, |_: &[u8], _: u32, _: u32, _: u32| zstd(&vec![0; 32 << 20]))]
#[case::zstd_long_before_checksum(r#""bytes","crc32c","zstd""#, |_: &[u8], _: u32, _: u32, _: u32| zstd(&vec![0; 32 << 20]))]
#[case::gzip_short(r#""bytes","gzip""#, |s: &[u8], _: u32, _: u32, _: u32| gzip(&s[1..]))]
#[case::gzip_long(r#""bytes","gzip""#, |_: &[u8], _: u32, _: u32, _: u32| gzip(&vec![0; 32 << 20]))]
#[case::gzip_long_before_checksum(r#""bytes","crc32c","gzip""#, |_: &[u8], _: u32, _: u32, _: u32| gzip(&vec![0; 32 << 20]))]
#[case::gzip_cut(r#""bytes","gzip""#, |s: &[u8], _: u32, _: u32, _: u32| { let mut v = gzip(s); v.pop(); v })]
#[case::checksum(r#""bytes","crc32c""#, |s: &[u8], _: u32, _: u32, _: u32| { let mut v = with_crc32c(s.to_vec()); v[0] ^= 1; v })]
#[case::png_of_another_size(r#""png""#, |s: &[u8], w: u32, h: u32, c: u32| png(&s[..(w * (h - 1) * c) as usize], w, h - 1, c))]
#[case::webp_of_another_size(r#""webp""#, |s: &[u8], w: u32, h: u32, c: u32| webp(&s[..(w * (h - 1) * c) as usize], w, h - 1, c))]
#[case::jpeg_of_another_size(r#""jpeg""#, |_: &[u8], _: u32, _: u32, _: u32| jpeg_tile())]
fn chunks_of_another_size_are_errors(
    #[case] codecs: &str,
    #[case] encode: lamelle_testkit::zarr::Encode,
) {
    let z = Zarr {
        levels: vec![(32, 32)],
        ..packed(codecs, encode)
    };
    let e = open(&z)
        .unwrap()
        .read(ReadRequest::at_level(0, 0, 0, 32, 32))
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
}

/// A stored chunk past `tile_bytes` is not fetched, nor one past `decode_pixels` decoded.
#[rstest]
#[case::tile_bytes(|l: &mut Limits| l.tile_bytes = ByteSize::bytes(1000))]
#[case::decode_pixels(|l: &mut Limits| l.decode_pixels = 1000)]
fn limits_apply(#[case] tighten: fn(&mut Limits)) {
    let mut limits = Limits::DEFAULT;
    tighten(&mut limits);
    let s = engine()
        .open_with(
            memory(&Zarr::default().files(), ZARR_DIR),
            OpenOptions::default().with_limits(limits),
        )
        .unwrap();
    assert!(s.read(ReadRequest::at_level(0, 0, 0, 32, 32)).is_err());
}

#[cfg(feature = "fuzzing")]
#[test]
#[ignore = "writes the fuzz seeds: LAMELLE_FUZZ_SEEDS=<dir>"]
fn write_fuzz_seed() {
    let one = |z: Zarr| Zarr {
        levels: vec![(24, 20)],
        chunk: (16, 16),
        shard: Some((2, 2)),
        ..z
    };
    for (name, z) in [
        ("shard-bytes", Zarr::default()),
        ("shard-zstd-crc32c", of_bytes("zstd+crc32c")),
        ("shard-gzip", of_bytes("gzip")),
        ("shard-planes", laid_out(of_bytes("zstd"), "planes")),
        ("shard-png", packed(r#"{"name":"png"}"#, png)),
        ("shard-webp", packed(r#"{"name":"webp"}"#, webp)),
        (
            "shard-index-first",
            laid_out(Zarr::default(), "index first"),
        ),
    ] {
        let mut z = one(z);
        // the seed's files are those of an array without other dimensions
        z.singles.clear();
        let input = crate::fuzzing::bundle_input("zarr", &z.files());
        crate::fuzzing::write_fuzz_seed("zarr", name, &input);
    }
    let jpeg = |codec: &str| Zarr {
        chunk: (64, 64),
        ..packed(codec, |_, _, _, _| jpeg_tile())
    };
    // levels down to one pixel, a chunk of the first left out
    let shards = |codec: &str| Zarr {
        levels: vec![(120, 100), (30, 25), (1, 1)],
        shard: Some((3, 3)),
        is_missing: |level, x, y, _| (level, x, y) == (0, 1, 0),
        ..jpeg(codec)
    };
    let own = r#"{"name":"example.jpeg","configuration":{"quality":90}}"#;
    let file = Zarr {
        levels: vec![(64, 64)],
        ..jpeg(r#"{"name":"jpeg"}"#)
    };
    for (name, z) in [
        ("file-jpeg", file),
        ("shard-jpeg", shards(r#"{"name":"jpeg"}"#)),
        ("shard-jpeg-own-name", shards(own)),
    ] {
        let input = crate::fuzzing::bundle_input("zarr", &z.files());
        crate::fuzzing::write_fuzz_seed("zarr", name, &input);
    }
}

/// Every seed of the fuzz target is a slide, whose levels all read.
#[cfg(feature = "fuzzing")]
#[test]
fn the_fuzz_seeds_open_and_read() {
    let seeds = concat!(env!("CARGO_MANIFEST_DIR"), "/fuzz/seeds/zarr");
    let engine = crate::fuzzing::engine();
    let mut most_levels = 0;
    for seed in std::fs::read_dir(seeds).unwrap() {
        let path = seed.unwrap().path();
        let data = std::fs::read(&path).unwrap();
        let (open, files) = crate::fuzzing::files("zarr", &data).unwrap();
        let files: Vec<_> = files.into_iter().map(|(p, b)| (p.to_string(), b)).collect();
        let s = engine
            .open(memory(&files, open))
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for (i, l) in s.levels().iter().enumerate() {
            let (w, h) = (l.width as u32, l.height as u32);
            s.read(ReadRequest::at_level(i, 0, 0, w, h))
                .unwrap_or_else(|e| panic!("{}, level {i}: {e}", path.display()));
        }
        most_levels = most_levels.max(s.levels().len());
    }
    assert_eq!(most_levels, 3);
}

/// Images that hold other samples than their chunk: an error, not pixels made to fit.
#[rstest]
#[case::grey_png(r#""png""#, |s: &[u8], w: u32, h: u32, _: u32| png(&s[..(w * h) as usize], w, h, 1), "files")]
#[case::grey_png_behind_a_checksum(r#""png","crc32c""#, |s: &[u8], w: u32, h: u32, _: u32| with_crc32c(png(&s[..(w * h) as usize], w, h, 1)), "shards")]
#[case::png_of_three_colours(r#""png""#, |s: &[u8], w: u32, h: u32, _: u32| png(&s.repeat(3), w, h, 3), "planes")]
#[case::jpeg_of_three_colours(r#""jpeg""#, |_: &[u8], _: u32, _: u32, _: u32| jpeg_tile(), "planes")]
#[case::transparent_webp(r#""webp""#, |s: &[u8], w: u32, h: u32, _: u32| {
    let mut out = Vec::new();
    let rgba: Vec<u8> = s.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 9]).collect();
    image_webp::WebPEncoder::new(&mut out).encode(&rgba, w, h, image_webp::ColorType::Rgba8).unwrap();
    out
}, "files")]
fn images_of_other_samples_are_errors(
    #[case] codecs: &str,
    #[case] encode: lamelle_testkit::zarr::Encode,
    #[case] layout: &str,
) {
    let z = Zarr {
        levels: vec![(64, 64)],
        chunk: (64, 64),
        ..laid_out(packed(codecs, encode), layout)
    };
    let e = open(&z)
        .unwrap()
        .read(ReadRequest::at_level(0, 0, 0, 64, 64))
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
    assert!(e.to_string().contains("in a chunk of"), "{e}");
}

/// The settings of JPEG that say what the samples are mean the same under a name of the caller's; those
/// lamelle does not know, or none, change nothing.
#[rstest]
#[case::none("", Ok(true))]
#[case::empty(r#","configuration":{}"#, Ok(true))]
#[case::quality(r#","configuration":{"quality":90}"#, Ok(true))]
#[case::unknown(
    r#","configuration":{"example":{"tables":1},"space":"cmyk"}"#,
    Ok(true)
)]
#[case::rgb(r#","configuration":{"encoded_color_space":"rgb"}"#, Ok(false))]
#[case::own_rgb(
    r#","configuration":{"quality":90,"colorspace_jpeg":"RGB"}"#,
    Ok(false)
)]
#[case::cmyk(
    r#","configuration":{"encoded_color_space":"cmyk"}"#,
    Err("neither RGB, YCbCr nor grey")
)]
#[case::other_samples(r#","configuration":{"colorspace_data":"BGR"}"#, Err("not RGB"))]
#[case::tables(r#","configuration":{"tables":"AA=="}"#, Err("without their tables"))]
fn settings_of_jpeg_under_a_name_of_the_callers(
    #[case] configuration: &str,
    #[case] is_converted: std::result::Result<bool, &str>,
    #[values(None, Some((1, 1)))] shard: Option<(u32, u32)>,
) {
    let z = Zarr {
        levels: vec![(8, 8)],
        chunk: (8, 8),
        shard,
        ..packed(
            &format!(r#"{{"name":"example.jpeg"{configuration}}}"#),
            // without the APP0 segment: nothing in the image says what its samples are
            |_, _, _, _| [&JFIF[..2], &JFIF[20..]].concat(),
        )
    };
    let engine = Engine::builder()
        .threads(1)
        .zarr_codec("example.jpeg", ZarrCodec::Jpeg)
        .build()
        .unwrap();
    let opened = engine.open(memory(&z.files(), ZARR_DIR));
    match is_converted {
        Ok(is_converted) => {
            let img = opened.unwrap().read(ReadRequest::at_level(0, 0, 0, 8, 8));
            let img = img.unwrap();
            let px = img.as_bytes()[..3].iter().zip([200u8, 60, 40]);
            let is_right = px.into_iter().all(|(&a, b)| a.abs_diff(b) <= 1);
            assert_eq!(is_right, is_converted, "{:?}", &img.as_bytes()[..3]);
        }
        Err(says) => {
            let e = opened.err().unwrap();
            assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");
            assert!(e.to_string().contains(says), "{e}");
        }
    }
}

/// 8 x 8 pixels of (200, 60, 40) as a JFIF image writer makes them: stored as YCbCr.
const JFIF: &[u8] = &[
    0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
    0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0xff, 0xdb, 0x00, 0x43, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0xff, 0xc0,
    0x00, 0x11, 0x08, 0x00, 0x08, 0x00, 0x08, 0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11,
    0x01, 0xff, 0xc4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0xff, 0xc4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xc4, 0x00,
    0x15, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x09, 0x0a, 0xff, 0xc4, 0x00, 0x14, 0x11, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xda, 0x00, 0x0c, 0x03, 0x01,
    0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3f, 0x00, 0x0f, 0x8e, 0xf5, 0x20, 0x3f, 0xff, 0xd9,
];

/// A JPEG codec whose configuration says that its images are stored as RGB: `jpeg` follows the
/// markers of the image when it has any, and `imagecodecs_jpeg` the configuration.
#[rstest]
#[case::ycbcr(
    r#""jpeg","configuration":{"encoded_color_space":"ycbcr"}"#,
    true,
    true
)]
#[case::rgb(r#""jpeg","configuration":{"encoded_color_space":"rgb"}"#, true, false)]
#[case::own_ycbcr(
    r#""imagecodecs_jpeg","configuration":{"colorspace_jpeg":"YCbCr"}"#,
    true,
    true
)]
#[case::own_rgb(
    r#""imagecodecs_jpeg","configuration":{"colorspace_jpeg":"RGB"}"#,
    false,
    false
)]
#[case::own_unsaid(
    r#""imagecodecs_jpeg","configuration":{"colorspace_jpeg":null}"#,
    true,
    true
)]
fn jpeg_of_rgb_is_not_converted(
    #[case] codec: &str,
    #[case] with_marker: bool,
    #[case] without: bool,
) {
    // SOI, then the APP0 segment of 18 bytes
    let unmarked: lamelle_testkit::zarr::Encode = |_, _, _, _| [&JFIF[..2], &JFIF[20..]].concat();
    let marked: lamelle_testkit::zarr::Encode = |_, _, _, _| JFIF.to_vec();
    for (encode, is_converted) in [(marked, with_marker), (unmarked, without)] {
        let z = Zarr {
            levels: vec![(8, 8)],
            chunk: (8, 8),
            ..packed(&format!(r#"{{"name":{codec}}}"#), encode)
        };
        let img = open(&z)
            .unwrap()
            .read(ReadRequest::at_level(0, 0, 0, 8, 8))
            .unwrap();
        let px = img.as_bytes().as_chunks::<3>().0;
        let is_right = px.iter().all(|p| {
            p.iter()
                .zip([200u8, 60, 40])
                .all(|(&a, b)| a.abs_diff(b) <= 1)
        });
        assert_eq!(is_right, is_converted, "{:?}", px[0]);
    }
}
