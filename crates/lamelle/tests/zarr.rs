//! OME-Zarr through the public API: an image opened by its directory, and a codec under a name of
//! the caller's.

use lamelle::{Engine, ReadRequest, config::ZarrCodec, error::ErrorKind, metadata::Container};
use lamelle_testkit::{
    slides::TempDir,
    zarr::{BYTES, ZARR_DIR, Zarr, with_crc32c, zarr_pixel},
};

#[test]
fn a_codec_under_a_name_of_the_callers() -> lamelle::Result<()> {
    let image = Zarr {
        shard: Some((2, 2)),
        codecs: format!(r#"{BYTES},{{"name":"example.checksum"}}"#),
        encode: |samples, _, _, _| with_crc32c(samples.to_vec()),
        ..Zarr::default()
    };
    let dir = TempDir::new("zarr");
    for (path, bytes) in image.files() {
        let path = dir.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    let path = dir.0.join(ZARR_DIR);

    let refused = Engine::builder().threads(1).build()?.open_blocking(&path);
    let refused = refused.err().unwrap();
    assert_eq!(refused.kind(), ErrorKind::Unsupported);
    assert!(refused.to_string().contains("example.checksum"));

    let taken = Engine::builder().zarr_codec("bytes", ZarrCodec::Crc32c);
    assert_eq!(taken.build().err().unwrap().kind(), ErrorKind::Caller);

    let engine = Engine::builder()
        .threads(1)
        .zarr_codec("example.checksum", ZarrCodec::Crc32c)
        .build()?;
    let slide = engine.open_blocking(&path)?;
    assert_eq!(slide.info().container, Container::Zarr);
    let request = ReadRequest::builder()
        .level(1)
        .location(20, 10)
        .size(25, 20)
        .build();
    let want: Vec<u8> = (10..30)
        .flat_map(|y| (20..45).flat_map(move |x| zarr_pixel(1, x, y)))
        .collect();
    assert_eq!(slide.read(request)?.as_bytes(), want);
    Ok(())
}
