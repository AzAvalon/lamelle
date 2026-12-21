//! Builds an engine with settings of its own, makes it the default, then reports its state at
//! run time: the tile cache, the decode threads, the limits on what a read may ask for.
//!
//! ```text
//! cargo run --release -p lamelle --example settings -- CMU-1.svs
//! ```
//!
//! Every setting is optional and there are no environment variables. The default engine is
//! replaced before the first slide is opened on it.

use std::error::Error;

use lamelle::{ByteSize, Engine, ReadRequest, blocking::Slide, config::Limits};

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args().nth(1).ok_or("usage: settings SLIDE")?;

    // a server whose clients choose the regions: refuse large ones
    let mut limits = Limits::default();
    limits.read_bytes = ByteSize::mib(64);
    let engine = Engine::builder()
        // decoded tiles of every slide together (default 256 MiB)
        .tile_cache(ByteSize::mib(1024))
        // decode threads: in a container, size them from the CPUs it is given, not the
        // machine's cores
        .threads(4)
        .limits(limits)
        .build()?;
    Engine::set_global(engine).map_err(|_| "the default engine was already in use")?;

    let slide = Slide::open(&path)?;
    let level = slide.levels().len() - 1;
    slide.read(
        ReadRequest::builder()
            .location(0, 0)
            .level(level)
            .size(1024, 1024)
            .build(),
    )?;
    let engine = slide.engine();
    println!(
        "tile cache in use: {} KiB",
        engine.stats().tiles.bytes >> 10
    );
    engine.clear();
    println!("after clear: {} KiB", engine.stats().tiles.bytes >> 10);

    // too large for read_bytes: an error, nothing allocated
    match slide.read(
        ReadRequest::builder()
            .location(0, 0)
            .level(0)
            .size(8192, 8192)
            .build(),
    ) {
        Ok(_) => println!("read 8192×8192"),
        Err(e) => println!("8192×8192 refused: {e}"),
    }
    Ok(())
}
