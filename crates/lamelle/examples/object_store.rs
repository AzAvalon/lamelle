//! Reads a slide in place from an object store: `s3://`, `gs://`, `az://` or `https://` URLs
//! (features `s3`, `gcs`, `azure`, `http`), and prints the requests it took.
//!
//! ```text
//! AWS_REGION=us-east-1 cargo run --release -p lamelle --features s3 --example object_store -- s3://bucket/CMU-1.svs
//! ```
//!
//! Credentials and endpoints come from the usual environment variables (`AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, `AWS_ENDPOINT` for MinIO, RustFS, Cloudflare R2...). A
//! server on plain HTTP also needs `AWS_ALLOW_HTTP=true`.

use std::{error::Error, time::Instant};

use lamelle::{ReadRequest, blocking::Slide};

fn main() -> Result<(), Box<dyn Error>> {
    let url = std::env::args().nth(1).ok_or("usage: object_store URL")?;

    let start = Instant::now();
    let slide = Slide::open(&url)?;
    // the counters of the engine's store; they only grow
    let opened = slide.engine().stats().store.unwrap_or_default();
    println!(
        "opened in {:.0} ms: {} requests, {} KiB",
        start.elapsed().as_secs_f64() * 1e3,
        opened.requests,
        opened.bytes_requested >> 10
    );

    // a 2048 px square in the middle of the slide, at full resolution
    let level = &slide.levels()[0];
    let x = i64::try_from(level.width / 2)?.saturating_sub(1024);
    let y = i64::try_from(level.height / 2)?.saturating_sub(1024);
    let start = Instant::now();
    let region = slide.read(
        ReadRequest::builder()
            .location(x, y)
            .level(0)
            .size(2048, 2048)
            .build(),
    )?;
    let read = slide.engine().stats().store.unwrap_or_default();
    println!(
        "read {}×{} in {:.0} ms: {} requests, {} KiB",
        region.width(),
        region.height(),
        start.elapsed().as_secs_f64() * 1e3,
        read.requests.saturating_sub(opened.requests),
        read.bytes_requested.saturating_sub(opened.bytes_requested) >> 10
    );
    Ok(())
}
