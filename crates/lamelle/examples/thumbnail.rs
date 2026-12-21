//! Saves a thumbnail of a slide as a PNG image (feature `deepzoom`).
//!
//! ```text
//! cargo run --release -p lamelle --features deepzoom --example thumbnail -- CMU-1.svs 1024 thumbnail.png
//! ```
//!
//! `Slide::thumbnail` reads the coarsest level large enough whole and resizes it once, keeping
//! the aspect ratio inside the box asked for.

use std::{error::Error, fs::File, io::BufWriter};

use lamelle::blocking::Slide;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        return Err("usage: thumbnail SLIDE MAX_SIDE OUT.png".into());
    }
    let slide = Slide::open(&args[1])?;
    let side: u32 = args[2].parse()?;

    let image = slide.thumbnail(side, side)?;

    let mut encoder = png::Encoder::new(
        BufWriter::new(File::create(&args[3])?),
        image.width(),
        image.height(),
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(image.as_bytes())?;
    println!("{}×{} -> {}", image.width(), image.height(), args[3]);
    Ok(())
}
