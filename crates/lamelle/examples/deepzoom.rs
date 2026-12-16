//! Writes a Deep Zoom pyramid (a `.dzi` descriptor and its tiles) that OpenSeadragon can show
//! (feature `deepzoom`). Only the coarsest levels are written by default: a full pyramid of a
//! large slide is hundreds of thousands of tiles.
//!
//! ```text
//! cargo run --release -p lamelle --features deepzoom --example deepzoom -- CMU-1.svs out/ [levels]
//! ```
//!
//! Writes `out/slide.dzi` and `out/slide_files/<level>/<col>_<row>.png`.

use std::{error::Error, fs::File, io::BufWriter, path::Path};

use lamelle::{
    blocking::{DeepZoom, Slide},
    deepzoom::DeepZoomOptions,
};

const TILE: u32 = 254;
const OVERLAP: u32 = 1;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        return Err("usage: deepzoom SLIDE OUT_DIR [LEVELS]".into());
    }
    let slide = Slide::open(&args[1])?;
    let out = Path::new(&args[2]);
    let levels: usize = args.get(3).map_or(Ok(10), |s| s.parse())?;

    let options = DeepZoomOptions::default()
        .with_tile_size(TILE)
        .with_overlap(OVERLAP);
    let dz = DeepZoom::new(&slide, options)?;
    let (width, height) = dz.level_dimensions()[dz.level_count() - 1];
    std::fs::create_dir_all(out)?;
    let dzi = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Image xmlns="http://schemas.microsoft.com/deepzoom/2008" Format="png" Overlap="{OVERLAP}" TileSize="{TILE}">
  <Size Width="{width}" Height="{height}"/>
</Image>
"#
    );
    std::fs::write(out.join("slide.dzi"), dzi)?;

    // level 0 is 1×1 pixel, the last level is the full resolution
    for level in 0..dz.level_count().min(levels) {
        let dir = out.join("slide_files").join(level.to_string());
        std::fs::create_dir_all(&dir)?;
        let (cols, rows) = dz.level_tiles()[level];
        for row in 0..rows {
            for col in 0..cols {
                let tile = dz.tile(level, col, row)?;
                let path = dir.join(format!("{col}_{row}.png"));
                let mut encoder = png::Encoder::new(
                    BufWriter::new(File::create(path)?),
                    tile.width(),
                    tile.height(),
                );
                encoder.set_color(png::ColorType::Rgb);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.write_header()?.write_image_data(tile.as_bytes())?;
            }
        }
        println!("level {level}: {cols}×{rows} tiles");
    }
    Ok(())
}
