//! Reads every 224 px patch of a slide at about 0.5 µm/px, skipping the patches outside the
//! regions that hold data, and prints the throughput: the reading pattern of a model's
//! inference over a slide.
//!
//! ```text
//! cargo run --release -p lamelle --example patches -- CMU-1.svs
//! ```

use std::{error::Error, time::Instant};

use lamelle::{ReadRequest, blocking::Slide};

const PATCH: u32 = 224;
const TARGET_MPP: f64 = 0.5;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        return Err("usage: patches SLIDE".into());
    }
    let slide = Slide::open(&args[1])?;

    // the level closest to 0.5 µm/px without going coarser (0.25 µm/px when the slide does not say)
    let mpp = slide.info().mpp.map_or(0.25, |(x, _)| x);
    let level = slide.best_level(TARGET_MPP / mpp);

    // the areas that hold data (the scanned tissue): the whole level when the format does not
    // say, and none when the level is empty
    let areas = slide.data_regions(level)?;

    let start = Instant::now();
    let mut patches: u32 = 0;
    for area in areas {
        let (x1, y1) = (
            area.x.saturating_add_unsigned(area.width),
            area.y.saturating_add_unsigned(area.height),
        );
        for y in (area.y..y1).step_by(PATCH as usize) {
            for x in (area.x..x1).step_by(PATCH as usize) {
                let image = slide.read(
                    ReadRequest::builder()
                        .location(x, y)
                        .level(level)
                        .size(PATCH, PATCH)
                        .build(),
                )?;
                std::hint::black_box(image);
                patches = patches.checked_add(1).ok_or("too many patches")?;
            }
        }
    }
    let seconds = start.elapsed().as_secs_f64();
    println!(
        "{patches} patches of level {level} in {seconds:.2} s: {:.0} patches/s",
        f64::from(patches) / seconds
    );
    Ok(())
}
