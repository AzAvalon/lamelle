//! Reads one region of a slide and saves it as a PPM image (any viewer opens it).
//!
//! ```text
//! cargo run --release -p lamelle --example read_region -- CMU-1.svs 0 1000 1000 512 512 region.ppm
//! ```
//!
//! `x` and `y` are in pixels of the level read, not of level 0. A region may extend past the
//! level: areas without data hold the slide's background colour.

use std::{
    error::Error,
    fs::File,
    io::{BufWriter, Write},
};

use lamelle::{Image, ReadRequest, blocking::Slide};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 8 {
        return Err("usage: read_region SLIDE LEVEL X Y WIDTH HEIGHT OUT.ppm".into());
    }
    let slide = Slide::open(&args[1])?;
    let level: usize = args[2].parse()?;
    let (x, y): (i64, i64) = (args[3].parse()?, args[4].parse()?);
    let (width, height): (u32, u32) = (args[5].parse()?, args[6].parse()?);

    let level_info = slide.levels().get(level).ok_or("no such level")?;
    println!(
        "level {level}: {}×{}, downsample {:.3}",
        level_info.width, level_info.height, level_info.downsample
    );

    // RGB by default
    let image = slide.read(
        ReadRequest::builder()
            .location(x, y)
            .level(level)
            .size(width, height)
            .build(),
    )?;
    save_ppm(&image, &args[7])?;
    println!(
        "saved {}×{} pixels to {}",
        image.width(),
        image.height(),
        args[7]
    );
    Ok(())
}

/// A binary PPM: a short text header, then the RGB bytes row by row.
fn save_ppm(image: &Image, path: &str) -> Result<(), Box<dyn Error>> {
    let mut out = BufWriter::new(File::create(path)?);
    write!(out, "P6\n{} {}\n255\n", image.width(), image.height())?;
    out.write_all(image.as_bytes())?;
    out.flush()?;
    Ok(())
}
