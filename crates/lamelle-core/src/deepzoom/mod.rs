//! Deep Zoom pyramids of a slide (feature `deepzoom`): the tiles a Deep Zoom viewer
//! (OpenSeadragon, ...) asks for, read from the slide's native levels and resized.
//!
//! ```no_run
//! use lamelle_core::deepzoom::{DeepZoom, DeepZoomOptions};
//!
//! let slide = lamelle_core::Slide::open("slide.svs")?;
//! let dz = DeepZoom::new(&slide, DeepZoomOptions::default().with_overlap(1))?;
//! let top = dz.level_count() - 1; // the full-resolution level
//! let tile = dz.tile(top, 3, 2)?; // RGB, at most 256 x 256 px with the overlap
//! # Ok::<(), lamelle_core::Error>(())
//! ```
//!
//! The geometry is OpenSlide's `deepzoom.py`: level `n - 1` is the slide's level 0, each
//! level below halves it (sizes rounded up) down to 1 x 1 px; tiles are `tile_size` px plus
//! `overlap` px on every inner edge; with `limit_bounds`, the pyramid covers the slide's
//! `openslide.bounds-*` rectangle, each native level's part of it being its size scaled by the
//! bounds' share of level 0 (rounded up).
//!
//! Unlike `deepzoom.py`, regions are computed in the coordinates of the native level they read
//! (lamelle reads in level coordinates), never through level 0: OpenSlide rounds a region's
//! level-0 origin to an integer, then divides it by a non-integer downsample (4.0001 on a
//! GT450 SVS), so a tile can start one pixel off its neighbour's end. Here a region starts at
//! the level pixel below its exact start (rounded down) and is as long as the Deep Zoom tile
//! needs, rounded up, without passing the end of the level (or of its bounds).
//!
//! Every Deep Zoom level needs a native level to read from: see [`LevelSelection`]. Reads at
//! another scale are resized with [`ResizeFilter`] (SIMD, `fast_image_resize`; its types do not
//! appear in this API), on the calling thread for the blocking calls and on the engine's decode
//! pool for the async ones. With [`DeepZoomOptions::reduced_decode`], a level read from a
//! native level at least twice as fine decodes JPEG and JPEG 2000 tiles at 1/2, 1/4 or 1/8 of
//! their size first ([`ReadRequest::with_reduce`](crate::ReadRequest::with_reduce)). With
//! [`DeepZoomOptions::composed_levels`] (off by default), the overview levels are made from the
//! next finer level through cached blocks ([`DeepZoom::composed`]), in bounded memory whatever
//! the slide; without it, every tile is its native region read whole and resized once.

mod compose;
mod handle;
mod options;
mod pyramid;
mod resize;

pub use compose::MAX_THUMBNAIL_PIXELS;
pub use handle::DeepZoom;
pub use options::{DeepZoomOptions, LevelSelection, ResizeFilter};
pub use pyramid::TileRegion;
