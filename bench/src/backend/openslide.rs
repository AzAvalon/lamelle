//! OpenSlide through openslide-rs (the C library installed on the system).

use std::path::Path;

use openslide_rs::{Address, Region as OsRegion, Size};

use super::{Backend, Library};
use crate::scan::{LevelInfo, Region};

pub struct OpenSlide(openslide_rs::OpenSlide);

impl OpenSlide {
    /// Opens with its own tile cache of `cache_bytes`.
    pub fn open(path: &Path, cache_bytes: usize) -> Option<OpenSlide> {
        openslide_rs::OpenSlide::new_with_cache(path, cache_bytes)
            .ok()
            .map(OpenSlide)
    }

    fn region(r: &Region) -> OsRegion {
        // OpenSlide takes level-0 coordinates
        OsRegion {
            size: Size { w: r.w, h: r.h },
            level: r.level,
            address: Address {
                x: r.x0 as u32,
                y: r.y0 as u32,
            },
        }
    }
}

impl Backend for OpenSlide {
    fn library(&self) -> Library {
        Library::OpenSlide
    }

    fn levels(&self) -> Vec<LevelInfo> {
        let (dims, ds) = (
            self.0.all_level_dimensions(),
            self.0.all_level_downsamples(),
        );
        dims.iter()
            .zip(ds)
            .map(|(d, &downsample)| LevelInfo {
                width: u64::from(d.w),
                height: u64::from(d.h),
                downsample,
            })
            .collect()
    }

    fn mpp(&self) -> Option<f64> {
        self.0
            .properties()
            .openslide_properties
            .mpp_x
            .map(f64::from)
    }

    fn try_read(&self, r: &Region) -> Result<usize, String> {
        // premultiplied ARGB, as OpenSlide returns it
        self.0
            .read_region(&Self::region(r))
            .map(|b| b.len())
            .map_err(|e| e.to_string())
    }

    fn try_read_rgb(&self, r: &Region) -> Result<Vec<u8>, String> {
        self.0
            .read_image_rgb(&Self::region(r))
            .map(|i| i.into_raw())
            .map_err(|e| e.to_string())
    }
}
