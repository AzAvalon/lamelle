//! Tissue profiles: where each slide has tissue, measured once with lamelle and saved, so that
//! every library reads the same workload.

use std::path::{Path, PathBuf};

use lamelle_bench::{
    Backend,
    backend::{clear_caches, lamelle_slide::LamelleSlide},
};

use crate::{
    args::Args,
    spec::{Spec, Storage, scratch, specs},
    workload::Profile,
};

/// The tissue profile of a slide: from `dir`, else measured with lamelle and saved there.
pub fn profile(spec: &Spec, dir: &Path) -> Result<Profile, String> {
    let file = dir.join(format!("{}.json", spec.name.replace(['/', ':'], "_")));
    if let Some(p) = Profile::load(&file) {
        return Ok(p);
    }
    // an engine of its own: the run's engine opens the slide first in its timed pass
    let slide: Box<dyn Backend> = Box::new(
        LamelleSlide::open_on(&lamelle_bench::side_engine(), spec.location.as_str())
            .ok_or_else(|| format!("{}: lamelle cannot open it", spec.location))?,
    );
    let p = Profile::measure(&spec.name, slide.as_ref())?;
    drop(slide);
    clear_caches();
    p.save(&file)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(p)
}

pub fn tissue_dir(a: &Args) -> PathBuf {
    a.get("tissue-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| scratch().join("tissue"))
}

/// `tissue`: measures (or loads) the tissue profiles of the slides, before a matrix: every run
/// then reads the same workload, and no run measures with another library before its own.
pub fn cmd_tissue(a: &Args) {
    lamelle_bench::setup_full(a.num("threads", 4), 256 << 20, |b| b);
    let storage = if a.get("storage") == Some("bucket") {
        Storage::Bucket
    } else {
        Storage::Fs
    };
    for s in specs(a, storage) {
        match profile(&s, &tissue_dir(a)) {
            Ok(p) => println!(
                "{}: {} x {} px, mpp {:?}, {} tissue cells",
                s.name,
                p.width,
                p.height,
                p.mpp,
                p.tissue.len()
            ),
            Err(e) => println!("{}: {e}", s.name),
        }
    }
}
