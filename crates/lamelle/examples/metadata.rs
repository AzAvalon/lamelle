//! Prints what a slide says about itself: format, pyramid, resolution, properties, the regions
//! that hold data. Saves its associated images (label, macro, thumbnail...) as PPM files and its
//! ICC profile, when it has them.
//!
//! ```text
//! cargo run --release -p lamelle --example metadata -- CMU-1.svs out/
//! ```

use std::{
    error::Error,
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};

use lamelle::{Image, blocking::Slide};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        return Err("usage: metadata SLIDE OUT_DIR".into());
    }
    let slide = Slide::open(&args[1])?;
    let out = Path::new(&args[2]);
    std::fs::create_dir_all(out)?;

    let info = slide.info();
    println!(
        "format: {} ({}), vendor {:?}",
        info.container, info.flavor, info.vendor
    );
    println!(
        "microns per pixel: {:?}, objective: {:?}",
        info.mpp, info.objective_power
    );
    for (i, level) in slide.levels().iter().enumerate() {
        println!(
            "level {i}: {}×{}, downsample {:.3}, tiles {}×{}",
            level.width, level.height, level.downsample, level.tile_width, level.tile_height
        );
    }

    // OpenSlide-compatible names: openslide.vendor, openslide.objective-power, ...
    for (key, value) in slide.properties() {
        println!("{key} = {value}");
    }

    // where level 0 holds data (the whole level when the format does not say)
    for region in slide.data_regions(0)? {
        println!(
            "data at ({}, {}), {}×{}",
            region.x, region.y, region.width, region.height
        );
    }

    for associated in slide.associated() {
        let name = &associated.name;
        let image = slide.read_associated(name)?; // RGB
        let path = out.join(format!("{name}.ppm"));
        save_ppm(&image, &path)?;
        println!(
            "associated image {name}: {}×{} -> {}",
            image.width(),
            image.height(),
            path.display()
        );
    }

    // read from the file only when asked
    if let Some(icc) = slide.icc_profile()? {
        let path = out.join("profile.icc");
        std::fs::write(&path, &icc)?;
        println!("ICC profile: {} bytes -> {}", icc.len(), path.display());
    }
    Ok(())
}

/// A binary PPM: a short text header, then the RGB bytes row by row.
fn save_ppm(image: &Image, path: &Path) -> Result<(), Box<dyn Error>> {
    let mut out = BufWriter::new(File::create(path)?);
    write!(out, "P6\n{} {}\n255\n", image.width(), image.height())?;
    out.write_all(image.as_bytes())?;
    out.flush()?;
    Ok(())
}
