//! Keeps the bytes fetched from an object store on local disk (feature `s3`): the second read
//! of a slide only checks that the slide has not changed. With `keep`, the cache survives restarts of the process; with
//! open traces, later opens of a slide fetch everything its first open read in one go.
//!
//! ```text
//! cargo run --release -p lamelle --features s3 --example disk_cache -- s3://bucket/CMU-1.svs cache/
//! ```

use std::error::Error;

use lamelle::{ByteSize, Engine, ReadRequest, config::DiskCache, config::StoreOptions};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        return Err("usage: disk_cache URL CACHE_DIR".into());
    }
    let dir = std::path::Path::new(&args[2]);

    let disk_cache = DiskCache::new(dir.join("bytes"))
        .max_bytes(ByteSize::gib(16))
        .keep(true);
    let store = StoreOptions::default()
        .disk_cache(Some(disk_cache))
        .open_traces(Some(dir.join("traces")));
    let engine = Engine::builder().store(store).build()?;

    for pass in ["first", "second"] {
        let before = engine.stats().store.map_or(0, |s| s.requests);
        let slide = engine.open_blocking(args[1].as_str())?;
        let level = slide.levels().len() / 2;
        slide.read(
            ReadRequest::builder()
                .location(0, 0)
                .level(level)
                .size(2048, 2048)
                .build(),
        )?;
        // decoded tiles and the block cache too, so that the second pass reads the bytes again
        engine.clear();
        let stats = engine.stats().store.unwrap_or_default();
        println!(
            "{pass} pass: {} requests; disk cache: {} hits, {} MiB on disk",
            stats.requests - before,
            stats.disk_hits,
            stats.disk_bytes >> 20
        );
    }
    Ok(())
}
